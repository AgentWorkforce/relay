//! Execution dispatch for `RelayCommands`.
use super::{build, resolve_socket, session_command, RelayCommands};
use crate::cli::{output, user_error};
use crate::relay;
use anyhow::Result;
use std::path::Path;

pub fn run(command: RelayCommands) -> Result<()> {
    // `read` prints the message and its note itself.
    if !matches!(command, RelayCommands::Read { .. }) {
        if let Some((target, session, body)) = session_command(&command) {
            return relay::session_cli::run(&target.resolve()?, &session, body);
        }
    }
    let handlers: &[fn(RelayCommands) -> Result<Option<RelayCommands>>] = &[
        try_run_daemon,
        try_run_local,
        try_run_spawn,
        try_run_claude_hook,
        try_run_other_hook,
    ];
    let mut remaining = command;
    for handler in handlers {
        match handler(remaining)? {
            Some(next) => remaining = next,
            None => return Ok(()),
        }
    }
    fallback_error(remaining)
}

fn run_call(method: &str, params: &str, socket: Option<&Path>) -> Result<()> {
    let params: serde_json::Value =
        serde_json::from_str(params).map_err(|_| user_error("--params must be JSON."))?;
    let result = relay::cli::call(socket, method, params, std::time::Duration::from_secs(60))?;
    output::emit(serde_json::json!({ "result": result }));
    Ok(())
}

fn try_run_daemon(command: RelayCommands) -> Result<Option<RelayCommands>> {
    match command {
        RelayCommands::Serve {
            socket,
            app_data_dir,
            exit_on_stdin_eof,
            headless,
            connect_ephemeral,
            cli_managed,
            observer,
        } => relay::daemon::serve(relay::daemon::ServeOptions {
            socket: socket.or_else(|| observer.then(relay::observer::socket_name)),
            app_data_dir,
            exit_on_stdin_eof,
            headless,
            connect_ephemeral,
            cli_managed,
            observer,
        })
        .map(|()| None),
        RelayCommands::Observe { core, socket } => {
            relay::observe::run(core, socket.as_deref()).map(|()| None)
        }
        RelayCommands::Call {
            method,
            params,
            socket,
        } => run_call(&method, &params, socket.as_deref()).map(|()| None),
        other => Ok(Some(other)),
    }
}

fn try_run_local(command: RelayCommands) -> Result<Option<RelayCommands>> {
    match command {
        RelayCommands::SocketRequest {
            target,
            method,
            path,
            body,
        } => relay::cli::socket_request(&target.resolve()?, &method, &path, body.as_deref())
            .map(|()| None),
        RelayCommands::Read {
            message_ref,
            dev,
            socket,
            profile,
        } => relay::cli::read_message(
            &resolve_socket(socket.as_deref(), dev, profile)?,
            &message_ref,
        )
        .map(|()| None),
        RelayCommands::Settings {
            changes,
            dev,
            socket,
            profile,
        } => relay::settings_cli::settings(socket.as_deref(), &build(dev, profile)?, &changes)
            .map(|()| None),
        RelayCommands::Subscribe {
            pull,
            remove,
            dev,
            socket,
            profile,
        } => relay::cli::subscribe(
            &resolve_socket(socket.as_deref(), dev, profile)?,
            &pull,
            remove,
        )
        .map(|()| None),
        other => Ok(Some(other)),
    }
}

fn spawn_build(
    dev: bool,
    profile: Option<String>,
    runtime: &Path,
) -> Result<relay::outbound::Build> {
    // Which build spawned this host: `--profile`, `--dev` (or a legacy
    // `spawned-dev` runtime folder), else Agent Relay.
    let development = dev || (profile.is_none() && runtime.ends_with("spawned-dev"));
    build(development, profile)
}

fn try_run_spawn(command: RelayCommands) -> Result<Option<RelayCommands>> {
    match command {
        RelayCommands::DevinSpawnHost {
            model,
            reasoning_effort,
            executable,
            directory,
            runtime,
            launch_id,
            full_access,
            dev,
            profile,
        } => relay::harness::devin::host::run(
            &relay::spawn::wire::ModelOptions {
                model,
                reasoning_effort,
            },
            &executable,
            &directory,
            &runtime,
            &launch_id,
            full_access,
            &spawn_build(dev, profile, &runtime)?,
        )
        .map(|()| None),
        RelayCommands::DevinSpawnMcp { dev, profile } => {
            relay::harness::devin::mcp::run(&build(dev, profile)?).map(|()| None)
        }
        RelayCommands::DroidSpawnHost {
            model,
            reasoning_effort,
            executable,
            directory,
            runtime,
            launch_id,
            dev,
            profile,
        } => relay::harness::droid::host::run(
            &relay::spawn::wire::ModelOptions {
                model,
                reasoning_effort,
            },
            &executable,
            &directory,
            &runtime,
            &launch_id,
            &spawn_build(dev, profile, &runtime)?,
        )
        .map(|()| None),
        RelayCommands::DroidSpawnMcp { dev, profile } => {
            relay::harness::droid::mcp::run(&build(dev, profile)?).map(|()| None)
        }
        RelayCommands::MuseSpawnMcp { dev, profile } => {
            relay::harness::relay_mcp::run(&build(dev, profile)?).map(|()| None)
        }
        RelayCommands::MuseSpawnHost {
            executable,
            log,
            arguments,
        } => relay::harness::muse::host::run(&executable, &log, &arguments).map(|()| None),
        other => Ok(Some(other)),
    }
}

fn try_run_claude_hook(command: RelayCommands) -> Result<Option<RelayCommands>> {
    match command {
        RelayCommands::ClaudeSessionHook {
            dev,
            socket,
            profile,
        } => {
            relay::cli::claude_session_hook(socket.as_deref(), &build(dev, profile)?).map(|()| None)
        }
        RelayCommands::ClaudeStopHook {
            dev,
            socket,
            profile,
        } => relay::cli::claude_stop_hook(socket.as_deref(), &build(dev, profile)?).map(|()| None),
        RelayCommands::ClaudeQuestionHook {
            dev,
            socket,
            profile,
        } => relay::cli::claude_question_hook(socket.as_deref(), &build(dev, profile)?)
            .map(|()| None),
        other => Ok(Some(other)),
    }
}

fn try_run_other_hook(command: RelayCommands) -> Result<Option<RelayCommands>> {
    match command {
        RelayCommands::CodexStopHook {
            dev,
            socket,
            profile,
        } => relay::cli::codex_stop_hook(socket.as_deref(), &codex_hook_build(dev, profile)?)
            .map(|()| None),
        RelayCommands::DevinHook { dev, question } => {
            relay::cli::devin_hook(dev, question).map(|()| None)
        }
        RelayCommands::CopilotHook { dev, event } => {
            relay::cli::copilot_hook(dev, &event).map(|()| None)
        }
        RelayCommands::AntigravityHook {
            dev,
            profile,
            event,
        } => relay::cli::antigravity_hook(dev, profile.as_deref(), &event).map(|()| None),
        RelayCommands::AntigravitySidecar { dev, profile } => {
            relay::cli::antigravity_sidecar(dev, profile.as_deref()).map(|()| None)
        }
        RelayCommands::CursorHook { dev, wait } => {
            relay::cli::cursor_hook(dev, wait).map(|()| None)
        }
        other => Ok(Some(other)),
    }
}

fn fallback_error(command: RelayCommands) -> Result<()> {
    if matches!(
        command,
        RelayCommands::AskOwnerQuestion { .. } | RelayCommands::GetOwnerQuestion { .. }
    ) {
        Err(user_error(
            "Owner question commands require a session socket.",
        ))
    } else {
        Err(user_error(
            "Name exactly one of --to, --address or --channel.",
        ))
    }
}

/// [`build`] for Agent Relay's Codex hook, whose failure says that the
/// hook's own command line is at fault (never the value it names).
pub(super) fn codex_hook_build(
    development: bool,
    profile: Option<String>,
) -> Result<relay::outbound::Build> {
    relay::outbound::Build::named(development, profile.as_deref()).map_err(|reason| {
        relay::daemon::SafeError(format!(
            "Agent Relay's Codex hook could not start: its command names no valid build. {reason}"
        ))
        .into()
    })
}
