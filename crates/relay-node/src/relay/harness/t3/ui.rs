//! Sessions started by a person in T3 Code. The regular session directory
//! owns their Relay registrations, and T3 Code owns their runtime and inbox.

use super::*;
use crate::relay::harness::messaging::{
    DeliverySupport, FramingPolicy, MessagePayload, MessagingCapabilities, MessagingHarness,
};
use crate::relay::sessions::DiscoveredSession;
use std::collections::HashSet;

const HOST: &str = "T3 Code";

/// The last catalog proved by the current pairing. Used to keep a Claude
/// process with a matching T3 thread id from appearing under a second route.
#[derive(Default)]
pub(super) struct UiThreads {
    pairing: String,
    environment: String,
    ids: BTreeSet<String>,
    project_roots: BTreeMap<String, String>,
}

#[derive(Default)]
pub(super) struct UiDirectories {
    pairing: String,
    checked: BTreeMap<Target, (Option<i64>, Option<String>)>,
    after: Option<Target>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    thread_id: String,
    project_id: String,
    title: String,
    created_by: String,
    creation_source: String,
    updated_at: String,
    #[serde(default)]
    relationship_to_parent: Option<String>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    worktree_path: Option<String>,
}

impl Thread {
    fn is_ui_chat(&self) -> bool {
        self.created_by == "user"
            && matches!(self.creation_source.as_str(), "web" | "mobile")
            && self.relationship_to_parent.as_deref() != Some("subagent")
            && self.archived != Some(true)
            && is_part(&self.thread_id)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    id: String,
    workspace_root: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadPage {
    threads: Vec<Thread>,
    next_cursor: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectPage {
    projects: Vec<Project>,
    next_cursor: Option<u64>,
}

#[derive(Deserialize)]
struct Read {
    thread: Thread,
}

fn decode<T: serde::de::DeserializeOwned>(value: Value, tool: &str) -> Result<T, CallError> {
    serde_json::from_value(value)
        .map_err(|_| CallError::Refused(format!("T3 Code returned an invalid {tool} result")))
}

fn pages<T>(
    connection: &mut Connection<'_>,
    tool: &str,
    mut arguments: Value,
    page: impl Fn(Value) -> Result<(Vec<T>, Option<u64>), CallError>,
) -> Result<Vec<T>, CallError> {
    let mut cursor = 0;
    let mut entries = Vec::new();
    for _ in 0..100 {
        arguments["cursor"] = json!(cursor);
        let (items, next) = page(connection.call(tool, arguments.clone())?)?;
        entries.extend(items);
        match next {
            None => return Ok(entries),
            Some(next) if next > cursor => cursor = next,
            _ => break,
        }
    }
    Err(CallError::Refused(
        "T3 Code's catalog did not finish paging".into(),
    ))
}

impl T3Adapter {
    /// None is an unavailable partition. An unpaired build has no rows.
    pub(crate) fn ui_sessions(&self) -> Option<Vec<DiscoveredSession>> {
        let Some(credential) = self.credential() else {
            return Some(Vec::new());
        };
        let result = self.read_ui_sessions(&credential);
        if matches!(result, Err(CallError::SignIn(_))) && !self.held_back(&credential) {
            self.note_sign_in(&credential, true);
        }
        let (environment, threads, projects) = result.ok()?;
        if !self.same_pairing(&credential) {
            return None;
        }
        let mut ids = BTreeSet::new();
        let sessions = threads
            .into_iter()
            .filter_map(|thread| {
                let id = target_id(&environment, &thread.thread_id);
                if !thread.is_ui_chat() || self.owned.contains(&id) || !ids.insert(thread.thread_id)
                {
                    return None;
                }
                Some(DiscoveredSession {
                    target: Target::new(SessionKind::T3, id),
                    title: thread.title,
                    directory: projects.get(&thread.project_id).cloned(),
                    updated_at_ms: crate::parse_iso_ms(&thread.updated_at),
                    host: Some(HOST.into()),
                    live: true,
                    holder: None,
                })
            })
            .collect();
        *self.ui_threads.lock().unwrap_or_else(|e| e.into_inner()) = UiThreads {
            pairing: Self::gate_key(&credential),
            environment,
            ids,
            project_roots: projects,
        };
        Some(sessions)
    }

    fn read_ui_sessions(
        &self,
        credential: &T3Credential,
    ) -> Result<(String, Vec<Thread>, BTreeMap<String, String>), CallError> {
        let (mut connection, environment) = self.connect(credential)?;
        let threads = pages(
            &mut connection,
            "t3_thread_list",
            json!({"limit": 100, "allProjects": true, "includeSubagents": false}),
            |value| {
                let page: ThreadPage = decode(value, "t3_thread_list")?;
                Ok((page.threads, page.next_cursor))
            },
        )?;
        let projects = if threads.iter().any(Thread::is_ui_chat) {
            pages(
                &mut connection,
                "t3_project_list",
                json!({"limit": 100}),
                |value| {
                    let page: ProjectPage = decode(value, "t3_project_list")?;
                    Ok((page.projects, page.next_cursor))
                },
            )?
            .into_iter()
            .filter(|project| Path::new(&project.workspace_root).is_absolute())
            .map(|project| (project.id, project.workspace_root))
            .collect()
        } else {
            BTreeMap::new()
        };
        Ok((environment, threads, projects))
    }

    pub(crate) fn ui_target_for_process(
        &self,
        table: &dyn crate::relay::process::ProcessTable,
        pid: i32,
        refresh_if_unread: bool,
        registered: &HashSet<Target>,
    ) -> Result<Option<Target>, String> {
        let credential = self.credential();
        if credential.is_none() && registered.is_empty() {
            return Ok(None);
        }
        let Some(tag) = table.environment_var(pid, THREAD_ENV) else {
            return Ok(None);
        };
        let thread = tag.trim();
        let Some(credential) = credential else {
            // A thread tag alone cannot prove the environment of a saved
            // registration. It can identify a possible duplicate while the
            // paired environment is unavailable.
            if registered.iter().any(|target| {
                target.kind == SessionKind::T3
                    && split_target(&target.id).is_some_and(|(_, id)| id == thread)
            }) {
                return Err(
                    "Reconnect T3 Code to check this chat's existing Relay address.".into(),
                );
            }
            return Ok(None);
        };
        let pairing = Self::gate_key(&credential);
        let catalog_unavailable = || {
            "Could not check for an existing Relay address in the paired T3 Code catalog. Try again when T3 Code is reachable.".to_string()
        };
        let catalog_is_cold = self
            .ui_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pairing
            != pairing;
        if refresh_if_unread && catalog_is_cold {
            self.ui_sessions().ok_or_else(catalog_unavailable)?;
        }
        let known = self.ui_threads.lock().unwrap_or_else(|e| e.into_inner());
        if known.pairing != pairing {
            return if refresh_if_unread {
                Err(catalog_unavailable())
            } else {
                Ok(None)
            };
        }
        Ok(known
            .ids
            .contains(thread)
            .then(|| Target::new(SessionKind::T3, target_id(&known.environment, thread))))
    }

    fn same_pairing(&self, credential: &T3Credential) -> bool {
        self.credential()
            .is_some_and(|current| Self::gate_key(&current) == Self::gate_key(credential))
    }

    fn read_thread(
        &self,
        connection: &mut Connection<'_>,
        credential: &T3Credential,
        thread_id: &str,
    ) -> Result<Thread, CallError> {
        let read = connection.call(
            "t3_thread_read",
            json!({"threadId": thread_id, "limit": 1, "runLimit": 1, "maxCharsPerItem": 1}),
        );
        if matches!(read, Err(CallError::SignIn(_))) {
            self.note_sign_in(credential, true);
        }
        let read: Read = decode(read?, "t3_thread_read")?;
        if read.thread.thread_id != thread_id {
            return Err(CallError::Refused(
                "T3 Code returned a different thread".into(),
            ));
        }
        Ok(read.thread)
    }

    fn read_ui_thread(
        &self,
        connection: &mut Connection<'_>,
        credential: &T3Credential,
        thread_id: &str,
    ) -> Result<Thread, InjectOutcome> {
        let thread = self
            .read_thread(connection, credential, thread_id)
            .map_err(|error| match &error {
                CallError::Tool { code, .. }
                    if code == "thread_not_found" || code == "thread_archived" =>
                {
                    InjectOutcome::Refused("The T3 Code thread is no longer active.".into())
                }
                _ => not_sent(error),
            })?;
        if thread.archived != Some(false) || !thread.is_ui_chat() {
            return Err(InjectOutcome::Refused(
                "The target is no longer a T3 Code UI chat that can receive messages.".into(),
            ));
        }
        Ok(thread)
    }

    /// Resolve actual worktrees before the ordinary directory policy sees
    /// candidates. Use one MCP connection for the pass.
    pub(crate) fn resolve_ui_directories(&self, rows: &mut [DiscoveredSession]) {
        let rows: Vec<_> = rows
            .iter_mut()
            .filter(|row| row.target.kind == SessionKind::T3)
            .collect();
        if rows.is_empty() {
            return;
        }
        let Some(credential) = self.credential() else {
            rows.into_iter().for_each(|row| row.live = false);
            return;
        };
        let pairing = Self::gate_key(&credential);
        let mut directories = self
            .ui_directories
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if directories.pairing != pairing {
            *directories = UiDirectories {
                pairing,
                ..Default::default()
            };
        }
        let listed: HashSet<_> = rows.iter().map(|row| row.target.clone()).collect();
        directories
            .checked
            .retain(|target, _| listed.contains(target));

        // A worktree read can be slow. Reuse successful reads while the
        // catalog revision matches, and continue after the last attempted
        // target so the same slow thread cannot starve the end of the list.
        let mut pending = Vec::new();
        for row in rows {
            match directories.checked.get(&row.target) {
                Some((at, path)) if row.updated_at_ms.is_some() && row.updated_at_ms == *at => {
                    if let Some(path) = path {
                        row.directory = Some(path.clone());
                    }
                }
                _ => {
                    row.live = false;
                    pending.push(row);
                }
            }
        }
        if pending.is_empty() {
            return;
        }
        pending.sort_unstable_by(|a, b| a.target.cmp(&b.target));
        if let Some(after) = &directories.after {
            let next = pending.partition_point(|row| row.target <= *after);
            pending.rotate_left(next);
        }
        drop(directories);

        let Ok((mut connection, environment)) = self.connect(&credential) else {
            return;
        };
        let deadline = Instant::now() + self.timeout;
        let mut checked = Vec::new();
        let mut after = None;
        for row in pending {
            if Instant::now() >= deadline || self.held_back(&credential) {
                break;
            }
            let Some((_, thread)) =
                split_target(&row.target.id).filter(|(env, _)| *env == environment)
            else {
                continue;
            };
            after = Some(row.target.clone());
            if let Ok(detail) = self.read_ui_thread(&mut connection, &credential, thread) {
                if !self.same_pairing(&credential) {
                    break;
                }
                let path = worktree(detail);
                checked.push((row.target.clone(), (row.updated_at_ms, path.clone())));
                if let Some(path) = path {
                    row.directory = Some(path);
                }
                row.live = true;
            }
        }
        if self.same_pairing(&credential) {
            let mut directories = self
                .ui_directories
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if directories.pairing == Self::gate_key(&credential) {
                directories.checked.extend(checked);
                directories.after = after;
            }
        }
    }

    /// Only a positive archive from the paired environment releases the
    /// Relay address. A disconnect, missing thread, or failed read does not.
    pub(crate) fn archived_ui_targets(&self, targets: &[Target]) -> HashSet<Target> {
        let Some(credential) = self.credential() else {
            return HashSet::new();
        };
        let catalog = self.ui_threads.lock().unwrap_or_else(|e| e.into_inner());
        let mut pending: Vec<_> = targets
            .iter()
            .filter(|target| target.kind == SessionKind::T3 && !self.owned.contains(&target.id))
            .filter_map(|target| {
                let (env, thread) = split_target(&target.id)?;
                let listed = catalog.pairing == Self::gate_key(&credential)
                    && catalog.environment == env
                    && catalog.ids.contains(thread);
                (!listed).then_some((target, env, thread))
            })
            .collect();
        drop(catalog);
        if pending.is_empty() {
            return HashSet::new();
        }
        let Ok((mut connection, environment)) = self.connect(&credential) else {
            return HashSet::new();
        };
        pending.retain(|(_, env, _)| *env == environment);
        pending.sort_unstable_by(|(a, _, _), (b, _, _)| a.cmp(b));
        {
            let after = self
                .ui_archive_after
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(after) = after.as_ref() {
                let next = pending.partition_point(|(target, _, _)| *target <= after);
                pending.rotate_left(next);
            }
        }
        let deadline = Instant::now() + self.timeout;
        let mut archived = HashSet::new();
        let mut last_attempt = None;
        for (target, _, thread) in pending {
            if Instant::now() >= deadline || self.held_back(&credential) {
                break;
            }
            last_attempt = Some(target.clone());
            if self
                .read_thread(&mut connection, &credential, thread)
                .is_ok_and(|detail| detail.archived == Some(true))
            {
                archived.insert(target.clone());
            }
        }
        // A timed-out read advances the cursor just as a success does.
        if let Some(target) = last_attempt {
            *self
                .ui_archive_after
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(target);
        }
        if self.same_pairing(&credential) {
            archived
        } else {
            HashSet::new()
        }
    }

    pub(crate) fn current_ui_session(
        &self,
        candidate: &DiscoveredSession,
    ) -> Option<DiscoveredSession> {
        let credential = self.credential()?;
        let (mut connection, thread_id) = self.connect_to(&credential, &candidate.target).ok()?;
        let thread = self
            .read_ui_thread(&mut connection, &credential, &thread_id)
            .ok()?;
        if !self.same_pairing(&credential) || self.owned.contains(&candidate.target.id) {
            return None;
        }
        let mut session = candidate.clone();
        let catalog = self.ui_threads.lock().unwrap_or_else(|e| e.into_inner());
        if catalog.pairing == Self::gate_key(&credential) {
            session.directory = catalog.project_roots.get(&thread.project_id).cloned();
        }
        set_worktree(&mut session, thread);
        Some(session)
    }

    fn deliver_ui(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        if self.owned.contains(&target.id) {
            return InjectOutcome::Refused("This thread belongs to a spawned Relay agent.".into());
        }
        let delivery_id = payload.delivery_id();
        if delivery_id.trim().is_empty() || delivery_id.len() > 256 {
            return InjectOutcome::Refused("The delivery has no valid T3 Code request id.".into());
        }
        let Some(credential) = self.credential() else {
            return InjectOutcome::Waiting("T3 Code is not connected to Agent Relay".into());
        };
        let (mut connection, thread) = match self.connect_to(&credential, target) {
            Ok(connected) => connected,
            Err(Refusal::Permanent(why)) => return InjectOutcome::Refused(why),
            Err(Refusal::Call(error)) => return not_sent(error),
        };
        if let Err(outcome) = self.read_ui_thread(&mut connection, &credential, &thread) {
            return outcome;
        }
        if !self.same_pairing(&credential) {
            return InjectOutcome::Waiting("The T3 Code pairing changed before delivery.".into());
        }
        self.queue_message(
            &mut connection,
            &credential,
            &thread,
            delivery_id,
            &payload.text,
        )
    }
}

fn set_worktree(session: &mut DiscoveredSession, thread: Thread) {
    if let Some(path) = worktree(thread) {
        session.directory = Some(path);
    }
}

fn worktree(thread: Thread) -> Option<String> {
    thread
        .worktree_path
        .filter(|path| Path::new(path).is_absolute())
}

pub(crate) struct UiMessaging(pub Arc<T3Adapter>);

impl MessagingHarness for UiMessaging {
    fn runtime_id(&self) -> &'static str {
        "t3"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::T3
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        MessagingCapabilities {
            wake: DeliverySupport::native("T3 Code MCP queue"),
            queue_next_message: DeliverySupport::native("T3 Code MCP queue"),
            interrupt: DeliverySupport::unsupported("Interrupt is unavailable for T3 UI chats."),
            pre_next_tool_use: DeliverySupport::unsupported(
                "T3 Code MCP does not support pre-tool delivery.",
            ),
            at_a_specific_time: DeliverySupport::unsupported(
                "Scheduled delivery requires a daemon MessageScheduler.",
            ),
        }
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.0.deliver_ui(target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.0.deliver_ui(target, payload)
    }
}
