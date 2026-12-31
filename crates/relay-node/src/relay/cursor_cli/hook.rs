//! Hook caller verification and execution for Cursor CLI and editor sessions.
use super::{drain, editor, held, inbox, payload_session, unclaim, wait, CursorConfig};
use crate::relay::daemon::TurnEndAdvisory;
use crate::relay::existing_session::platform;
use crate::relay::process::ProcessTable;
use serde_json::Value;

/// How many ancestors a hook climbs to its `cursor-agent`: Cursor runs a
/// hook through a shell, so it is normally the grandparent.
const HOOK_ANCESTRY: usize = 8;

/// What a hook runs under, when it may hand over a session's messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookCaller {
    /// The one `cursor-agent` holding the session's store.
    Cli { agent: i32 },
    /// A Cursor window's extension host (`editor`), which runs the
    /// conversation the payload names.
    Editor { host: i32 },
}

/// What the hook process `start` runs under, for `session_id`: the first
/// agent above the hook, of this user's. Either the `cursor-agent` holding
/// the session, when it is the one process holding that conversation's
/// store open, as discovery requires; or a Cursor editor window's extension
/// host, which runs every conversation of its window and runs their hooks
/// as its children, when the conversation is not another window's or a
/// CLI's (`editor::may_claim`). The editor's own `cursor-agent` worker is
/// walked past. The payload's id alone never drains a session's inbox,
/// and neither does a second Cursor that resumed the same conversation or a
/// hook any other agent runs.
pub fn hook_caller(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    start: i32,
    session_id: &str,
) -> Option<HookCaller> {
    let uid = crate::relay::peer::current_uid();
    let mut pid = start;
    for _ in 0..HOOK_ANCESTRY {
        if pid <= 1 {
            return None;
        }
        let process = table.process(pid)?;
        if process.uid == uid && super::is_cursor_process(table, pid) {
            let holder = held(config, table, uid, session_id).is_some_and(|held| held.pid == pid);
            if holder {
                return Some(HookCaller::Cli { agent: pid });
            }
            if !editor::is_editor_worker(table, pid) {
                return None;
            }
            pid = process.parent;
            continue;
        }
        if process.uid == uid && editor::is_editor_host(table, pid) {
            return (platform::SUPPORTED
                && editor::may_claim(config, table, uid, start, pid, session_id))
            .then_some(HookCaller::Editor { host: pid });
        }
        if crate::relay::hook_agents::is_claude_process(table, pid)
            || crate::relay::hook_agents::is_other_agent(table, pid)
        {
            return None;
        }
        pid = process.parent;
    }
    None
}

/// Whether the hook process `start` may hand over `session_id`'s messages
/// (`hook_caller`).
pub fn hook_caller_holds(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    start: i32,
    session_id: &str,
) -> bool {
    hook_caller(config, table, start, session_id).is_some()
}

/// Claims and records the editor conversation the hook process `start`
/// under `host` runs (`editor::claim`), so delivery and the session list see
/// it live. `false` when it may not, or the record failed: the hook then
/// hands nothing over.
pub fn record_editor_hook(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    start: i32,
    host: i32,
    payload: &Value,
) -> bool {
    payload_session(payload).is_some_and(|session_id| {
        editor::claim(
            config,
            table,
            start,
            host,
            session_id,
            editor::Workspace::Window(editor::payload_workspace(payload)),
        )
    })
}

/// One run of Agent Relay's hook for `payload` in the process `pid`. It
/// first notes a turn starting and retires a hook still waiting after
/// another turn of the conversation (`wait::turn_seen`); a
/// `beforeSubmitPrompt` adds only recording an editor conversation, so its
/// first tool call can register it (`editor_caller`), and hands nothing over.
/// Then, only under the caller `hook_caller` proves, it hands the
/// conversation's staged messages over through `write`, which says whether
/// the answer was written in full: claims are tombstoned once it was and
/// put back if not. With `watch` (the `stop` entry's `--wait`) a completed
/// turn, in the editor or a Cursor CLI session, waits for its next message
/// (`wait::wait`), once its `stop` noted the turn ended, and named it when
/// it ran no `beforeSubmitPrompt` (`wait::stop_seen`). `true` once it
/// answered.
pub fn run_hook(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    pid: i32,
    payload: &Value,
    watch: Option<&wait::Watch<'_>>,
    write: &mut dyn FnMut(&Value) -> bool,
) -> bool {
    run_hook_with(config, table, pid, payload, watch, None, write)
}

/// The build's turn-end advisory (`TurnEndAdvisories`) for a hook that runs
/// outside the core: `take` asks the core for the conversation's advisory,
/// `shown` acknowledges the ids once the answer carrying them is written.
pub struct TurnEnd<'a> {
    pub take: &'a dyn Fn(&str) -> Option<TurnEndAdvisory>,
    pub shown: &'a dyn Fn(&str, &[String]),
}

fn resolve_holder(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    pid: i32,
    session: &str,
    payload: &Value,
) -> Option<wait::Holder> {
    match hook_caller(config, table, pid, session)? {
        HookCaller::Cli { agent } => Some(wait::Holder::Cli { agent }),
        HookCaller::Editor { host } => record_editor_hook(config, table, pid, host, payload)
            .then_some(wait::Holder::Editor { host }),
    }
}

fn take_turn_end(
    turn_end: Option<&TurnEnd<'_>>,
    payload: &Value,
    session: &str,
    ids: &mut Option<Vec<String>>,
) -> Option<TurnEndAdvisory> {
    let advisory = turn_end
        .filter(|_| payload["hook_event_name"] == "stop" && payload["status"] == "completed")
        .and_then(|turn_end| (turn_end.take)(session));
    *ids = advisory.as_ref().map(|advisory| advisory.ids.clone());
    advisory
}

/// [`run_hook`], also handing a completed turn the build's turn-end
/// advisory through `turn_end`. It is asked for only once the hook is
/// proven to run under the conversation's holder, and only for a `stop`
/// whose turn completed. It goes with the answer given at once as the turn
/// ends (`answer_now`, or the first claim of a waiting `stop`), never with
/// one a wait gives later, and is acknowledged only once that answer is
/// written. Its `followup_message` starts a new turn, whose own stop asks
/// again; the plugin's `take` is one-shot, so that stop finds none.
pub fn run_hook_with(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    pid: i32,
    payload: &Value,
    watch: Option<&wait::Watch<'_>>,
    turn_end: Option<&TurnEnd<'_>>,
    write: &mut dyn FnMut(&Value) -> bool,
) -> bool {
    wait::turn_seen(config, payload);
    let Some(session) = payload_session(payload) else {
        return false;
    };
    let Some(holder) = resolve_holder(config, table, pid, session, payload) else {
        return false;
    };
    if payload["hook_event_name"] == "beforeSubmitPrompt" {
        let _ = wait::observe(config, table, pid, holder, payload);
        return false;
    }
    wait::stop_seen(config, payload);
    if wait::stale_stop(config, payload) {
        return false;
    }
    let _ = wait::observe(config, table, pid, holder, payload);
    let mut advisory = None;
    let mut ids = None;
    let answered = match watch {
        Some(watch) if wait::waits_after(payload) => {
            let mut take = || take_turn_end(turn_end, payload, session, &mut ids);
            wait::wait_with_take(
                config,
                table,
                holder,
                payload,
                watch,
                (&mut advisory, &mut take),
                write,
            ) == wait::Ended::Answered
        }
        _ => {
            advisory = take_turn_end(turn_end, payload, session, &mut ids);
            !wait::stale_stop(config, payload) && answer_now(config, payload, &mut advisory, write)
        }
    };
    if answered && payload["hook_event_name"] == "stop" {
        let _ = wait::continued(config, payload);
    }
    // Taken out of the option only once an answer carrying it was written.
    if let (Some(ids), None, Some(turn_end)) = (ids, &advisory, turn_end) {
        (turn_end.shown)(session, &ids);
    }
    answered
}

/// What the hook prints when it hands nothing over: `beforeSubmitPrompt`
/// must say the prompt may go on.
pub fn no_answer(payload: &Value) -> Value {
    if payload["hook_event_name"] == "beforeSubmitPrompt" {
        serde_json::json!({ "continue": true })
    } else {
        serde_json::json!({})
    }
}

fn answer_now(
    config: &CursorConfig,
    payload: &Value,
    advisory: &mut Option<TurnEndAdvisory>,
    write: &mut dyn FnMut(&Value) -> bool,
) -> bool {
    let text = advisory.as_ref().map(|advisory| advisory.text.as_str());
    let Some(answer) = inbox::hook_answer_with(config, payload, text) else {
        return false;
    };
    let written = write(&answer.output);
    if written {
        drain(&answer.claimed);
        advisory.take();
    } else {
        unclaim(config, &answer.claimed);
    }
    written
}

/// The caller a tool process `pid` of the editor's agent is, once the walk
/// up from it reaches the extension host `host` of this user's: the
/// conversation its `CURSOR_CONVERSATION_ID` names, claimed for this host
/// (`editor::claim`), or nobody. A tool naming its conversation vouches for
/// it as a hook it ran itself would, so a new conversation's first tool
/// call can put it on the relay before Cursor writes the transcript a hook
/// that names none needs. While the window holds another live conversation
/// (`editor::holds_another`), nobody.
pub fn editor_caller(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    pid: i32,
    host: i32,
) -> Option<String> {
    if !platform::SUPPORTED || !editor::is_editor_host(table, host) {
        return None;
    }
    let session_id = editor::tool_conversation(table, pid, host)?;
    // With several conversations live in this window, the tag picks among
    // them unproven: the caller is nobody until the others go idle or the
    // window closes. A window with one conversation is unaffected.
    if editor::holds_another(
        config,
        table,
        crate::relay::peer::current_uid(),
        host,
        &session_id,
    ) {
        return None;
    }
    let workspace = table
        .cwd(pid)
        .map(|path| path.to_string_lossy().into_owned());
    editor::claim(
        config,
        table,
        pid,
        host,
        &session_id,
        editor::Workspace::Fallback(workspace.as_deref()),
    )
    .then_some(session_id)
}
