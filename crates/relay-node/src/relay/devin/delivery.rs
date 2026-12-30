//! Devin pipe injection, inbox staging, and lifecycle hook draining/settlement.

use super::{held, inbox, is_session_id, DevinConfig, DEVIN};
use crate::relay::existing_session::platform;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::ProcessTable;
use std::io::Write;
use std::path::{Path, PathBuf};

/// `pipe:[N]` the child's fd 0 names, so the parent's descriptor for the
/// same pipe is its write end.
fn pipe_inode_of(path: &Path) -> Option<String> {
    let target = std::fs::read_link(path).ok()?;
    let text = target.to_str()?;
    text.strip_prefix("pipe:[")?
        .strip_suffix(']')
        .map(str::to_string)
}

/// A `devin` session's `acp` child speaks ACP over a stdio pipe its REPL
/// parent owns. `/proc` lets a same-uid process open that descriptor: the
/// parent's fd whose pipe inode matches the child's stdin is a write end
/// the relay can put a `session/prompt` on, waking even an idle session —
/// the same request the REPL sends when the person types. `None` when any
/// link of the chain is missing or unreadable, so delivery falls back to
/// the inbox queue.
pub(super) fn inject_fd(
    proc_root: &Path,
    table: &dyn ProcessTable,
    acp_pid: i32,
) -> Option<PathBuf> {
    let parent = table.process(acp_pid)?.parent;
    if parent <= 0 {
        return None;
    }
    let stdin = proc_root.join(acp_pid.to_string()).join("fd").join("0");
    let inode = pipe_inode_of(&stdin)?;
    let entries = std::fs::read_dir(proc_root.join(parent.to_string()).join("fd")).ok()?;
    for entry in entries.flatten() {
        if pipe_inode_of(&entry.path()).as_deref() == Some(inode.as_str()) {
            return Some(entry.path());
        }
    }
    None
}

/// `session/prompt` is newline-framed JSON-RPC; a write above `PIPE_BUF`
/// could interleave with the REPL's own writes and corrupt both frames.
pub(super) const PIPE_PROMPT_MAX: usize = 4096;

/// Writes one `session/prompt` frame on the descriptor `fd` names, one
/// atomic line at most `PIPE_PROMPT_MAX` bytes. Nonblocking: an acp not
/// reading its stdin makes the inbox the route rather than a stalled
/// delivery loop.
pub(super) fn pipe_prompt(
    fd: &Path,
    session_id: &str,
    message_id: &str,
    text: &str,
) -> std::io::Result<()> {
    let id: String = message_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect();
    let frame = serde_json::json!({
        "jsonrpc": "2.0",
        "id": format!("relay-{id}"),
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": text}],
        },
    });
    let mut line = frame.to_string();
    line.push('\n');
    if line.len() > PIPE_PROMPT_MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "prompt frame exceeds PIPE_BUF",
        ));
    }
    use platform::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(platform::O_NONBLOCK)
        .open(fd)
        .and_then(|mut file| file.write_all(line.as_bytes()))
}

/// Queues `text` for the session: a `session/prompt` straight into the
/// live session's `acp` stdin when its pipe is reachable — an immediate
/// user turn that wakes even an idle session — else its inbox file,
/// renamed into place once written and synced, so a hook boundary never
/// reads a partial message. The pipe's `Delivered` is the session's turn;
/// the inbox's `Accepted` hands the message to the session's own queue,
/// which a lifecycle hook drains when it next fires.
pub fn send(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    send_with_legacy_dev(config, table, uid, session_id, message_id, text, false)
}

fn check_data_dir(data_dir: &Path) -> Option<InjectOutcome> {
    match std::fs::metadata(data_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(InjectOutcome::Waiting(
            "that Devin session is not running".into(),
        )),
        Err(_) => Some(InjectOutcome::Retry(
            "Could not inspect Devin's data root.".into(),
        )),
        Ok(meta) if !meta.is_dir() => Some(InjectOutcome::Retry(
            "Devin's data root is unavailable.".into(),
        )),
        Ok(_) => None,
    }
}

fn oversized_outcome(
    result: std::io::Result<Option<PathBuf>>,
    inspect_label: &str,
) -> Option<InjectOutcome> {
    match result {
        Ok(Some(path)) => Some(InjectOutcome::Refused(format!(
            "This older oversized Devin message is retained for recovery at {}. It was not automatically delivered.",
            path.display()
        ))),
        Err(_) => Some(InjectOutcome::Retry(format!(
            "Could not inspect Devin's {inspect_label} message; its delivery remains queued."
        ))),
        Ok(None) => None,
    }
}

fn check_staged_target(target: &Path, text: &str) -> Option<InjectOutcome> {
    if !target.exists() {
        return None;
    }
    match inbox::staged_body_matches(target, text) {
        Ok(true) => Some(InjectOutcome::Accepted(
            "in Devin's local inbox; delivery has not yet been confirmed".into(),
        )),
        Ok(false) => Some(InjectOutcome::Refused(
            "The same Devin message ID was reused with a different body.".into(),
        )),
        Err(_) => Some(InjectOutcome::Retry(
            "Could not read Devin's staged message; its delivery remains queued.".into(),
        )),
    }
}

fn check_existing_delivery(
    inbox: &Path,
    target: &Path,
    name: &str,
    text: &str,
) -> Option<InjectOutcome> {
    // A delivery id hands off exactly once. `Accepted` is retried by the
    // delivery runtime until the delivery leaves its queue, so a repeat
    // `send` for the same id must converge rather than stage again: a
    // tombstone proves the hook already consumed it (the message did reach
    // the session — `Delivered`), a still-staged file is the same handoff
    // waiting for a boundary. Without this the same DM can land repeatedly.
    if inbox.join(DRAINED_DIR).join(name).exists() {
        return Some(InjectOutcome::Delivered);
    }
    if let Some(outcome) = oversized_outcome(inbox::recovery::retained(inbox, name), "retained") {
        return Some(outcome);
    }
    if let Some(outcome) =
        oversized_outcome(inbox::recovery::oversized_locked(inbox, target), "staged")
    {
        return Some(outcome);
    }
    check_staged_target(target, text)
}

fn handed_off_outcome() -> InjectOutcome {
    // A staged file is `Accepted`, not `Delivered`: the session's own queue
    // holds it durably, but no hook boundary has shown it to the session.
    InjectOutcome::Accepted(
        "in the session's inbox; its next lifecycle hook boundary drains it".into(),
    )
}

fn write_private_temp(staging: &Path, text: &str) -> std::io::Result<()> {
    // One message id stages the same bytes, so a leftover `.tmp` from an
    // interrupted attempt is simply rewritten. The file is private either
    // way: the permissions are set on the inode, not only at creation, so a
    // permissive umask or a reused `.tmp` cannot leave relayed mail
    // world-readable.
    use platform::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(staging)
        .and_then(|mut file| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
}

fn stage_inbox_message(inbox: &Path, target: &Path, name: &str, text: &str) -> InjectOutcome {
    let staging = inbox.join(format!(".{name}.tmp"));
    if let Err(error) = std::fs::create_dir_all(inbox) {
        return InjectOutcome::Retry(format!("could not open the session's inbox: {error}"));
    }
    if let Err(error) = write_private_temp(&staging, text) {
        return InjectOutcome::Retry(format!("could not write the session's inbox: {error}"));
    }
    match std::fs::rename(&staging, target) {
        Ok(()) => {
            // The rename's directory entry must reach disk as well: without
            // the directory's sync a crash can lose a delivery the relay
            // already settled.
            match std::fs::File::open(inbox).and_then(|dir| dir.sync_all()) {
                Ok(()) => handed_off_outcome(),
                Err(error) => InjectOutcome::Retry(format!(
                    "could not sync the session's inbox directory: {error}"
                )),
            }
        }
        // The delivery was already placed: this duplicate settles too.
        Err(_) if target.exists() => handed_off_outcome(),
        Err(error) => {
            InjectOutcome::Retry(format!("could not place the session's inbox file: {error}"))
        }
    }
}

pub(crate) fn send_with_legacy_dev(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
    message_id: &str,
    text: &str,
    legacy_dev_runtime: bool,
) -> InjectOutcome {
    // Devin's host, pipes and hooks are Unix tools: refused on Windows.
    if let Some(reason) = platform::unsupported(DEVIN) {
        return InjectOutcome::Refused(reason);
    }
    if !is_session_id(session_id) || message_id.is_empty() {
        return InjectOutcome::Refused("invalid Devin session id".into());
    }
    if text.trim().is_empty() {
        return InjectOutcome::Refused("invalid Devin message size".into());
    }
    if let Some(outcome) = crate::relay::harness::devin::deliver_with_legacy_dev(
        config,
        table,
        session_id,
        message_id,
        text,
        legacy_dev_runtime,
    ) {
        return outcome;
    }
    if let Some(outcome) = check_data_dir(&config.data_dir) {
        return outcome;
    }
    let name = inbox::message_file(session_id, message_id);
    let inbox = config.inbox();
    let target = inbox.join(&name);
    // Route selection and staging share the hook/ACP claim lock. A racing
    // claimant cannot remove a staged file between observation and the pipe
    // fallback and make one delivery take both routes.
    let _route = match inbox::route_lock(&inbox) {
        Ok(lock) => lock,
        Err(_) => return InjectOutcome::Retry("could not lock Devin's inbox".into()),
    };
    if let Some(outcome) = inbox::observe_source_locked(&inbox, table, session_id, &name, text) {
        return outcome;
    }
    if let Some(outcome) = check_existing_delivery(&inbox, &target, &name, text) {
        return outcome;
    }
    if text.len() as u64 > inbox::MAX_TEXT {
        return InjectOutcome::Refused(
            "The Devin message exceeds the supported size; it was not staged.".into(),
        );
    }
    let Some(held) = held(config, table, uid, session_id) else {
        return InjectOutcome::Waiting("that Devin session is not running".into());
    };
    if let Some(fd) = inject_fd(Path::new("/proc"), table, held.pid) {
        // An unreachable, over-long or refused frame falls back to the
        // session's durable queue, which loses nothing the pipe would.
        if pipe_prompt(&fd, session_id, message_id, text).is_ok() {
            return InjectOutcome::Delivered;
        }
    }
    if let Some(waiting) = inbox::capacity_outcome(&inbox) {
        return waiting;
    }
    stage_inbox_message(&inbox, &target, &name, text)
}

/// The probe subcommand Devin's lifecycle hooks call.
pub const HOOK_SUBCOMMAND: &str = "devin-hook";

/// Lifecycle events the managed hook drains the inbox at. `PostToolUse`
/// delivers mid-turn, `Stop` at the turn's end, `UserPromptSubmit` with
/// the next prompt and `SessionStart` at launch.
pub const HOOK_EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"];

/// The event and tool Agent Relay's Devin hook hands questions over at:
/// Devin's `ask_user_question`, before it is shown (question escalation,
/// `relay::question`). Devin documents that `{"decision":"block",
/// "reason"}` blocks a tool with the reason shown to the agent, and that a
/// hook that times out, fails or answers what Devin cannot read does not
/// block (docs.devin.ai/cli/extensibility/hooks).
pub const QUESTION_EVENT: &str = "PreToolUse";
pub const QUESTION_TOOL: &str = "ask_user_question";
/// The question hook's matcher: Devin matches a regular expression against
/// the tool's name.
pub(super) const QUESTION_MATCHER: &str = "^ask_user_question$";
/// How long Devin waits for the question hook, in seconds: past the hook
/// client's own wait (`cli::QUESTION_HOOK_WAIT`).
pub const QUESTION_TIMEOUT_SECS: u64 = 30;
/// The question hook's own flag on `devin-hook`. A build from before the
/// question hook stood apart from delivery counts any plain `devin-hook`
/// command as its delivery hooks being on; it does not know this command,
/// so after a rollback it neither reads delivery on nor takes questions
/// over.
pub const QUESTION_FLAG: &str = "--question";
/// Ends the question hook's command. An older helper rejects
/// `QUESTION_FLAG` with exit code 2, which Devin reads as "block the tool";
/// this turns any failure into 1, which Devin only logs, so after a
/// rollback Devin asks its questions itself. This build's question hook
/// always exits 0 (it blocks through its output).
pub const QUESTION_GUARD: &str = "|| exit 1";

/// Devin's answer for the question hook from `POST /claude/question`'s
/// answer: a block with the reason once the question went to the inbox,
/// and nothing otherwise, so Devin shows it.
pub fn question_hook_output(http_status: u16, body: &[u8]) -> Option<serde_json::Value> {
    let claude = crate::relay::claude::session_hook::question_hook_output(http_status, body);
    let reason = claude["hookSpecificOutput"]["permissionDecisionReason"].as_str()?;
    Some(serde_json::json!({"decision": "block", "reason": reason}))
}

/// The hook's answer to one lifecycle `payload` (what Devin writes on the
/// hook's stdin): pending inbox texts folded into one injection, shaped
/// per event — `additionalContext` while the session keeps working,
/// a `block` decision when it stops. With it come the inbox files the
/// texts were read from, to `settle` only after the answer is written.
/// `None` means say nothing and consume nothing: no pending message, an
/// event that does not inject, or `stop_hook_active` (the message then
/// waits for the next boundary rather than looping).
pub fn hook_answer(
    config: &DevinConfig,
    payload: &serde_json::Value,
) -> Option<(serde_json::Value, Vec<PathBuf>)> {
    hook_answer_in(&config.inbox(), payload)
}

/// [`hook_answer`] draining a specific inbox directory (used by legacy `--dev`
/// hooks to finish draining an unmigrated `inbox-dev.d` without reading
/// production's `inbox.d`).
pub(crate) fn hook_answer_in(
    inbox: &Path,
    payload: &serde_json::Value,
) -> Option<(serde_json::Value, Vec<PathBuf>)> {
    let event = payload["hook_event_name"].as_str()?;
    if !HOOK_EVENTS.contains(&event) {
        return None;
    }
    // A stop hook already answering a block must not block again — and the
    // message stays queued for the next boundary, never drained-and-lost.
    if event == "Stop" && payload["stop_hook_active"].as_bool().unwrap_or(false) {
        return None;
    }
    let session_id = payload["session_id"].as_str().unwrap_or("");
    let consumer = inbox::Consumer::hook().ok()?;
    let drained = inbox::claim_in(inbox, session_id, &consumer, 32).ok()?;
    if drained.is_empty() {
        return None;
    }
    let injected = format!(
        "[via Agent Relay — injected message]\n{}",
        drained
            .iter()
            .map(|pending| pending.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    );
    let output = match event {
        "Stop" => serde_json::json!({"decision": "block", "reason": injected}),
        _ => serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": event,
                "additionalContext": injected,
            }
        }),
    };
    Some((
        output,
        drained.into_iter().map(|pending| pending.path).collect(),
    ))
}

/// The inbox subdirectory `settle` moves consumed files into. A tombstone
/// is the only durable proof a delivery id was consumed — `send` reads it
/// to converge a retried handoff instead of staging a duplicate.
pub(super) const DRAINED_DIR: &str = "drained";

/// Tombstones past this count are pruned oldest-first, well beyond the
/// lifetime of any delivery still retrying.
const DRAINED_KEPT: usize = 1024;

pub(super) fn migrated_legacy_inbox(inbox: &Path) -> Option<PathBuf> {
    (inbox.file_name().and_then(|name| name.to_str()) == Some("inbox-dev.d"))
        .then(|| inbox.parent().map(|parent| parent.join("inbox.d")))
        .flatten()
        .filter(|migrated| {
            std::fs::symlink_metadata(migrated).is_ok_and(|meta| {
                meta.file_type().is_dir() && crate::platform::fs::owned_by_current_user(&meta)
            })
        })
}

fn settle_in(inbox: &Path, name: &std::ffi::OsStr) -> std::io::Result<()> {
    let src = inbox.join(name);
    if !src.exists() {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    let drained = inbox.join(DRAINED_DIR);
    let moved = std::fs::create_dir_all(&drained).and_then(|()| {
        let _ = platform::set_mode(&drained, 0o700);
        std::fs::rename(&src, drained.join(name))
    });
    match moved {
        Ok(()) => {
            prune_drained(&drained);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(error),
        Err(error) => {
            let _ = std::fs::remove_file(&src);
            prune_drained(&drained);
            Err(error)
        }
    }
}

/// Moves the inbox files a written hook answer consumed into `drained/` —
/// the tombstone `send` dedupes retries against. A file that resists the
/// move is removed outright; a resisted removal delivers again at a later
/// boundary — a possible repeat, never a loss.
pub fn settle(paths: &[PathBuf]) {
    for path in paths {
        if path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("claimed")
        {
            // A managed consumer and a lifecycle hook share the same durable
            // claim. Only this hook's own positively written answer settles it.
            let _ = inbox::settle_hook(path);
            continue;
        }
        let Some((inbox, name)) = path.parent().zip(path.file_name()) else {
            continue;
        };
        if let Err(error) = settle_in(inbox, name) {
            if error.kind() == std::io::ErrorKind::NotFound {
                if let Some(migrated) = migrated_legacy_inbox(inbox) {
                    let _ = settle_in(&migrated, name);
                }
            }
        }
    }
}

/// Keeps `drained/` bounded: tombstones only need to outlive a delivery's
/// retries, so beyond `DRAINED_KEPT` the oldest go first.
pub(super) fn prune_drained(drained: &Path) {
    let mut tombstones: Vec<PathBuf> = std::fs::read_dir(drained)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    if tombstones.len() <= DRAINED_KEPT {
        return;
    }
    let stamped = |path: &PathBuf| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    };
    tombstones.sort_by(|a, b| stamped(a).cmp(&stamped(b)).then_with(|| a.cmp(b)));
    for path in tombstones.into_iter().take(DRAINED_KEPT / 2) {
        let _ = std::fs::remove_file(path);
    }
}
