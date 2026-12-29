//! What the shell of an Antigravity `run_command` shows it was started to run.
use super::proof::{self, Platform};
use crate::relay::process::ProcessTable;

/// The command `run_command` gave the shell `pid`, as `platform` starts one:
/// a Unix shell with a terminal, or on Windows the system's own PowerShell.
pub(super) fn run_command_script(
    platform: Platform,
    table: &dyn ProcessTable,
    pid: i32,
) -> Option<String> {
    if platform == Platform::Windows {
        return system_powershell_command(platform, table, pid);
    }
    table
        .has_terminal(pid)
        .then(|| shell_command(table, pid))
        .flatten()
}

/// The command of `pid` when it is the system's own PowerShell.
pub(super) fn system_powershell_command(
    platform: Platform,
    table: &dyn ProcessTable,
    pid: i32,
) -> Option<String> {
    let shell = table.executable(pid)?;
    let powershell = proof::windows_powershell()?;
    if !proof::same_path(platform, &shell, &powershell) {
        return None;
    }
    powershell_command(&table.arguments(pid)).map(str::to_owned)
}

/// The command in the arguments of a PowerShell that the desktop app's
/// `run_command` started.
fn powershell_command(arguments: &[String]) -> Option<&str> {
    const SETUP: &str = "try { $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
        [Console]::OutputEncoding = $OutputEncoding } catch {}; ";
    match arguments {
        [_, flag, script] if flag == "-Command" => script.strip_prefix(SETUP),
        _ => None,
    }
}

/// The command a Unix shell was started to run.
pub(super) fn shell_command(table: &dyn ProcessTable, pid: i32) -> Option<String> {
    let args = table.arguments(pid);
    if args.is_empty() {
        return None;
    }
    let base = args[0].rsplit('/').next().unwrap_or("");
    let shell = matches!(
        base.trim_start_matches('-'),
        "sh" | "zsh" | "bash" | "dash" | "fish"
    );
    if shell && args.len() >= 3 && matches!(args[1].as_str(), "-c" | "-lc" | "-ic") {
        let script = args[2].as_str();
        if !script.is_empty() {
            return Some(script.to_owned());
        }
    }
    None
}
