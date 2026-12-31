//! Agent lifecycle and question hooks invoked by Devin and Cursor CLI.

use super::hooks::{
    session_hook_socket, turn_end_shown, turn_end_take, write_json_line, QUESTION_HOOK_WAIT,
};
use super::socket_response;
use crate::relay::outbound::Build;
use crate::relay::paths;
use crate::relay::store::SessionKind;
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;

fn devin_question_hook(development: bool, input: &[u8], payload: &Value) -> Result<()> {
    if payload["tool_name"] != crate::relay::devin::QUESTION_TOOL {
        return Ok(());
    }
    let output = session_hook_socket(None, &hook_build(development)).and_then(|socket| {
        let (status, body) = socket_response(
            &socket,
            "POST",
            "/claude/question",
            input,
            QUESTION_HOOK_WAIT,
        )
        .ok()?;
        crate::relay::devin::question_hook_output(status, &body)
    });
    if let Some(output) = output {
        let mut stdout = std::io::stdout();
        stdout.write_all(&serde_json::to_vec(&output)?)?;
        stdout.write_all(b"\n")?;
    }
    Ok(())
}

fn devin_turn_end(
    development: bool,
    payload: &Value,
    session: &str,
) -> Option<(std::path::PathBuf, crate::relay::daemon::TurnEndAdvisory)> {
    if payload["hook_event_name"] != "Stop"
        || payload["stop_hook_active"].as_bool().unwrap_or(false)
    {
        return None;
    }
    let socket = session_hook_socket(None, &hook_build(development))?;
    let advisory = turn_end_take(&socket, SessionKind::Devin, session)?;
    Some((socket, advisory))
}

/// Agent Relay's Devin lifecycle hook (`devin::DevinSettings` installs it).
/// Reads Devin's hook payload on stdin and prints the injection for the
/// event — pending inbox messages as `additionalContext` while the session
/// works, or a `block` decision when it stops. The files are removed only
/// once the answer is fully written, so a failed or partial write keeps
/// the queue for a later boundary. An empty inbox, an event that does not
/// inject or any failure prints nothing and exits 0, so a hook boundary
/// can never break the session it observes. `--dev` selects Agent Relay
/// Dev's session socket (and drains an unmigrated legacy `inbox-dev.d` if
/// present, without reading production's `inbox.d`).
///
/// `question` is the question hook (`devin-hook --question`): it hands
/// `ask_user_question` over and never drains the inbox. A plain
/// `devin-hook` at PreToolUse, the question hook of an earlier build, hands
/// it over too.
pub fn devin_hook(development: bool, question: bool) -> Result<()> {
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 << 20).read_to_end(&mut input);
    let payload = serde_json::from_slice::<Value>(&input).unwrap_or_else(|_| json!({}));
    if question && payload["hook_event_name"] != crate::relay::devin::QUESTION_EVENT {
        return Ok(());
    }
    let home = match paths::home() {
        Ok(home) => home,
        Err(_) => return Ok(()),
    };
    // The question hook: Devin's ask_user_question goes to question
    // escalation, and is blocked with the reason once it was sent. Any
    // failure prints nothing, and Devin shows the question.
    if payload["hook_event_name"] == crate::relay::devin::QUESTION_EVENT {
        return devin_question_hook(development, &input, &payload);
    }
    let config = crate::relay::devin::DevinConfig::from_env(&|key| std::env::var(key).ok(), &home);
    let legacy_dev_inbox = config.data_dir.join("relay").join("inbox-dev.d");
    // Hold a shared migration lock across reading, printing, and settling a
    // legacy `inbox-dev.d` queue so Dev startup migration (which takes an
    // exclusive lock) cannot move pending files underneath a running hook.
    let _migrate_guard = (development && owned_real_dir(&legacy_dev_inbox))
        .then(|| legacy_dev_inbox.parent())
        .flatten()
        .and_then(|parent| {
            crate::platform::fs::lock_shared(&parent.join(".inbox-migrate.lock")).ok()
        });
    let mut answer = if development {
        owned_real_dir(&legacy_dev_inbox)
            .then(|| crate::relay::devin::hook_answer_in(&legacy_dev_inbox, &payload))
            .flatten()
    } else {
        crate::relay::devin::hook_answer(&config, &payload)
    };
    // At a Stop not already continuing from a block, the build's turn-end
    // advisory from the core, after any pending messages or alone.
    let session = payload["session_id"].as_str().unwrap_or("");
    let turn_end = devin_turn_end(development, &payload, session);
    if !development {
        let _ = crate::relay::devin::activity::observe(
            &config,
            &crate::relay::process::SystemProcesses::default(),
            std::process::id() as i32,
            &payload,
            answer.is_some() || turn_end.is_some(),
        );
    }
    if let Some((_, advisory)) = &turn_end {
        let (output, consumed) = answer.unwrap_or_else(|| (json!({}), Vec::new()));
        answer = Some((
            crate::relay::turn_end_advisories::merge_stop(output, &advisory.text),
            consumed,
        ));
    }
    if let Some((output, consumed)) = answer {
        let mut stdout = std::io::stdout();
        if write_json_line(&mut stdout, &output).is_ok() {
            crate::relay::devin::settle(&consumed);
            if let Some((socket, advisory)) = &turn_end {
                turn_end_shown(socket, SessionKind::Devin, session, &advisory.ids);
            }
        }
    }
    Ok(())
}

fn owned_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type().is_dir() && crate::platform::fs::owned_by_current_user(&meta)
    })
}

fn hook_build(development: bool) -> Build {
    if development {
        Build::Development
    } else {
        Build::Production
    }
}

fn cursor_effective_config(
    development: bool,
    config: &crate::relay::cursor_cli::CursorConfig,
    legacy_dev_inbox: &Path,
) -> Option<crate::relay::cursor_cli::CursorConfig> {
    if development {
        owned_real_dir(legacy_dev_inbox)
            .then(|| config.clone().with_inbox(legacy_dev_inbox.to_path_buf()))
    } else {
        Some(config.clone())
    }
}

fn cursor_claim_while_waiting(
    development: bool,
    legacy_dev_inbox: &Path,
    settings: &crate::relay::cursor_cli::CursorSettings,
    claim: &mut dyn FnMut() -> Option<crate::relay::cursor_cli::wait::Ended>,
) -> Option<crate::relay::cursor_cli::wait::Ended> {
    use crate::relay::cursor_cli::wait as waiting;
    if development {
        let _migrate_guard = legacy_dev_inbox.parent().and_then(|parent| {
            crate::platform::fs::lock_shared(&parent.join(".inbox-migrate.lock")).ok()
        });
        if !owned_real_dir(legacy_dev_inbox) {
            return Some(waiting::Ended::Removed);
        }
        settings
            .while_waiting(claim)
            .unwrap_or(Some(waiting::Ended::Removed))
    } else {
        settings
            .while_waiting(claim)
            .unwrap_or(Some(waiting::Ended::Removed))
    }
}

fn run_cursor_hook_target(
    development: bool,
    wait: bool,
    target: &crate::relay::session_socket::ProviderHookTarget,
    payload: &Value,
    stdout: &mut impl Write,
) -> bool {
    use crate::relay::cursor_cli::{wait as waiting, CursorConfig, CursorSettings};
    let config = CursorConfig::from_env(&|key| target.env(key), &target.home);
    let table = crate::relay::process::SystemProcesses::default();
    // From this process, so its own environment is checked too.
    let pid = std::process::id() as i32;
    let settings = CursorSettings::new(
        &config,
        CursorSettings::command_for(&std::env::current_exe().unwrap_or_default()),
    );
    let legacy_dev_inbox = target
        .home
        .join(".agentworkforce")
        .join("desktop")
        .join("cursor")
        .join("inbox-dev.d");
    let Some(hook_config) = cursor_effective_config(development, &config, &legacy_dev_inbox) else {
        return false;
    };
    let mut answered = false;
    let interrupts = wait.then(waiting::Interrupts::install);
    let stopping = || {
        interrupts
            .as_ref()
            .is_some_and(waiting::Interrupts::requested)
    };
    let installed = || settings.waits() && (!development || owned_real_dir(&legacy_dev_inbox));
    let claiming = |claim: &mut dyn FnMut() -> Option<waiting::Ended>| {
        cursor_claim_while_waiting(development, &legacy_dev_inbox, &settings, claim)
    };
    let watch = wait.then(|| waiting::Watch {
        pid,
        until: std::time::Instant::now() + waiting::WAIT,
        poll: waiting::POLL,
        stopping: &stopping,
        installed: &installed,
        claiming: &claiming,
    });
    let mut write = |output: &Value| {
        answered = true;
        write_json_line(stdout, output).is_ok()
    };
    // The build's turn-end advisory, asked of the core only once
    // `run_hook_with` has proved this hook runs under the conversation's
    // holder and its turn completed.
    let take =
        |session: &str| turn_end_take(target.socket.as_deref()?, SessionKind::CursorCli, session);
    let shown = |session: &str, ids: &[String]| {
        if let Some(socket) = target.socket.as_deref() {
            turn_end_shown(socket, SessionKind::CursorCli, session, ids);
        }
    };
    let turn_end = crate::relay::cursor_cli::TurnEnd {
        take: &take,
        shown: &shown,
    };
    crate::relay::cursor_cli::run_hook_with(
        &hook_config,
        &table,
        pid,
        payload,
        watch.as_ref(),
        Some(&turn_end),
        &mut write,
    );
    answered
}

/// Agent Relay's Cursor CLI hook (`cursor_cli::CursorSettings` installs it
/// for `postToolUse`, `stop` and `beforeSubmitPrompt`). Reads Cursor's hook
/// payload and, only when this process runs under the `cursor-agent`
/// holding the payload's conversation or directly under a Cursor editor
/// window's extension host (which it records as running that
/// conversation), claims that session's staged messages and prints them:
/// `additional_context` after a tool call, `followup_message` when the turn
/// completes. With `--wait` (the `stop` entry) a completed turn with
/// nothing pending, in the editor or a CLI session, waits for its next
/// message instead
/// (`cursor_cli::wait`). A claim is tombstoned once the answer is written
/// and put back if it is not (`cursor_cli::run_hook`). Anything else exits 0
/// with `cursor_cli::no_answer`'s output (`{}`, or `{"continue":true}` for
/// `beforeSubmitPrompt`), so a hook can never break the session it runs in.
/// `--dev` selects Agent Relay Dev's session socket (and drains an unmigrated
/// legacy `inbox-dev.d` if present, without reading production's `inbox.d`).
pub fn cursor_hook(development: bool, wait: bool) -> Result<()> {
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 << 20).read_to_end(&mut input);
    let payload = serde_json::from_slice::<Value>(&input).unwrap_or_else(|_| json!({}));
    let mut stdout = std::io::stdout();
    let answered =
        crate::relay::session_socket::provider_hook_target(development).is_some_and(|target| {
            run_cursor_hook_target(development, wait, &target, &payload, &mut stdout)
        });
    if !answered {
        let output = crate::relay::cursor_cli::no_answer(&payload);
        stdout.write_all(output.to_string().as_bytes())?;
        stdout.write_all(b"\n")?;
    }
    Ok(())
}
