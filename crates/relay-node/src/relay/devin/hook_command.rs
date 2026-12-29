//! Recognizes Agent Relay hook commands for managed provider hook files.
use super::HOOK_SUBCOMMAND;
use std::path::Path;

/// Agent Relay's Devin hook: a delivery hook, or the question hook, which
/// ends in `QUESTION_FLAG` so that a build from before it does not count it
/// as delivery (`DevinSettings::question_entry`).
pub(super) fn is_ours(command: &str) -> bool {
    let body = command.trim();
    let body = body
        .strip_suffix(super::QUESTION_GUARD)
        .map(str::trim_end)
        .unwrap_or(body);
    let body = body
        .strip_suffix(super::QUESTION_FLAG)
        .filter(|rest| rest.ends_with(' '))
        .map(str::trim_end)
        .unwrap_or(body);
    is_ours_running(body, HOOK_SUBCOMMAND)
}

/// Whether `command` runs `subcommand` of one of our executables. Shared by
/// managed hook files (Devin's `config.json`, Cursor's `hooks.json`).
/// Recognizes legacy `--dev` commands and every profile build's helper
/// (`Agent Relay Dev Helper`, `Agent Relay Alpha Helper`) so cleanup and
/// upgrades still replace or remove pre-upgrade entries, and a profile build
/// finds its own.
pub(crate) fn is_ours_running(command: &str, subcommand: &str) -> bool {
    let body = command.trim();
    let body = body
        .strip_suffix(" --dev")
        .map(str::trim_end)
        .unwrap_or(body);
    let Some(executable) = body.strip_suffix(subcommand).map(str::trim_end) else {
        return false;
    };
    // The earlier `<executable> relay <subcommand>` form is ours too, so
    // setup replaces it with the current one.
    let executable = executable
        .strip_suffix(" relay")
        .map(str::trim_end)
        .unwrap_or(executable);
    let executable = executable
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .or_else(|| {
            executable
                .strip_prefix('\'')
                .and_then(|inner| inner.strip_suffix('\''))
        })
        .unwrap_or(executable);
    Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with("agent-relay")
                // `Agent Relay Helper`, and a profile build's
                // (`Agent Relay Dev Helper`, `Agent Relay Alpha Helper`).
                || name == "Agent Relay Helper"
                || (name.starts_with("Agent Relay ") && name.ends_with(" Helper"))
        })
}
