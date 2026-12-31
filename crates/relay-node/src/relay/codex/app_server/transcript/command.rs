//! Matching a process's command line (`argv`) against a script or argv
//! recorded in a Codex transcript.

/// Codex's exact PowerShell wrapper for UTF-8 console output. The transcript
/// records the requested script without it, while Windows exposes the
/// wrapped script in the child process's command line.
const POWERSHELL_UTF8_OUTPUT_PREFIX: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";

/// Whether a process running `argv` runs the command array `announced`:
/// exactly, or, when `announced` is `<shell> -c|-lc <script>` for a shell
/// [`script_runs`] knows, as that script. Another program's `-c` source is
/// never read as a shell script.
pub(crate) fn argv_runs(announced: &[String], argv: &[String]) -> bool {
    if announced.is_empty() || argv.is_empty() {
        return false;
    }
    if announced == argv {
        return true;
    }
    if powershell_wrapper_argv_runs(announced, argv) {
        return true;
    }
    plain_shell_script(announced).is_some_and(|script| script_runs(script, argv))
}

/// A command line program's lower-case basename, without Windows' `.exe`.
fn program_name(program: &str) -> String {
    let program = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    program.strip_suffix(".exe").unwrap_or(&program).to_string()
}

/// Whether `program flag <script>` is how a non-PowerShell shell runs a
/// script: `sh`, `bash`, `zsh`, `dash`, `ksh` or `fish` with `-c`/`-lc`, or
/// `cmd /c`.
fn is_plain_shell_flag(program: &str, flag: &str) -> bool {
    let program = program_name(program);
    let flag = flag.to_ascii_lowercase();
    (matches!(
        program.as_str(),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish"
    ) && matches!(flag.as_str(), "-c" | "-lc"))
        || (program == "cmd" && flag == "/c")
}

/// The script a supported non-PowerShell shell invocation runs.
fn plain_shell_script(argv: &[String]) -> Option<&str> {
    let count = argv.len();
    if count < 3 {
        return None;
    }
    is_plain_shell_flag(&argv[0], &argv[count - 2]).then_some(&argv[count - 1])
}

/// The script in a PowerShell argv accepted by Codex's shared PowerShell
/// parser. The command flag must immediately precede the final script; every
/// earlier option is from the parser's closed, argument-free option set.
fn powershell_script(argv: &[String]) -> Option<&str> {
    let count = argv.len();
    if count < 3 || !matches!(program_name(&argv[0]).as_str(), "powershell" | "pwsh") {
        return None;
    }
    let command = argv[count - 2].to_ascii_lowercase();
    if !matches!(command.as_str(), "-command" | "-c")
        || !argv[1..count - 2].iter().all(|option| {
            matches!(
                option.to_ascii_lowercase().as_str(),
                "-nologo" | "-noprofile"
            )
        })
    {
        return None;
    }
    Some(&argv[count - 1])
}

/// The two PowerShell argv shapes Codex 0.170 derives for a script literal:
/// `[pwsh, -Command, script]` for a login shell, or
/// `[pwsh, -NoProfile, -Command, script]` otherwise. Unlike an announced argv,
/// a literal carries no options to compare, so accepting the shared parser's
/// wider `-NoLogo`/`-c` grammar here would silently discard argv evidence.
fn codex_powershell_script(argv: &[String]) -> Option<&str> {
    if !matches!(
        argv.first().map(|program| program_name(program)).as_deref(),
        Some("powershell" | "pwsh")
    ) {
        return None;
    }
    match argv {
        [_, command, script] if command.eq_ignore_ascii_case("-Command") => Some(script),
        [_, profile, command, script]
            if profile.eq_ignore_ascii_case("-NoProfile")
                && command.eq_ignore_ascii_case("-Command") =>
        {
            Some(script)
        }
        _ => None,
    }
}

/// Whether Codex's exact PowerShell UTF-8 wrapper turns `script` into
/// `running`. No other prefix is ignored: the pending call still has to name
/// the complete command Codex asked PowerShell to run.
fn powershell_wrapper_runs(program: &str, script: &str, running: &str) -> bool {
    matches!(program_name(program).as_str(), "powershell" | "pwsh")
        && running.strip_prefix(POWERSHELL_UTF8_OUTPUT_PREFIX) == Some(script)
}

/// Whether Codex's PowerShell UTF-8 transform is the only difference between
/// an announced argv and the process argv. Upstream copies every argument
/// before the final script byte-for-byte, so the complete option sequence and
/// command flag must match; parsing each side independently would erase that
/// evidence.
fn powershell_wrapper_argv_runs(announced: &[String], argv: &[String]) -> bool {
    if announced.len() != argv.len() || announced.len() < 3 {
        return false;
    }
    let Some(script) = powershell_script(announced) else {
        return false;
    };
    let Some(running) = powershell_script(argv) else {
        return false;
    };
    announced[..announced.len() - 1] == argv[..argv.len() - 1]
        && powershell_wrapper_runs(&announced[0], script, running)
}

/// Whether a process running `argv` runs `script` as Codex runs a command:
/// `<shell> -c|-lc <script>` (PowerShell's `-Command`, `cmd /c`), or the
/// script's own words when the shell replaced itself with a lone command.
/// On PowerShell, Codex's exact UTF-8 output wrapper may precede the script.
pub(crate) fn script_runs(script: &str, argv: &[String]) -> bool {
    if script.trim().is_empty() || argv.is_empty() {
        return false;
    }
    if let Some(running) = codex_powershell_script(argv) {
        if running == script || powershell_wrapper_runs(&argv[0], script, running) {
            return true;
        }
    }
    if plain_shell_script(argv) == Some(script) {
        return true;
    }
    #[cfg(target_os = "macos")]
    if super::super::matches_retained_zsh_script(script, argv) {
        return true;
    }
    shell_words::split(script).is_ok_and(|words| words == argv)
}
