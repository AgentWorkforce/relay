//! Windows path comparison, hook shell checks, and `CommandLineToArgvW` splitting.

use super::{same_path, windows_cmd, Platform, TOOL_COMMAND_VAR};
use crate::relay::process::{ProcessInfo, ProcessTable};
use std::path::{Path, PathBuf};

/// `path` as Windows compares it: without a `\\?\` prefix, with backslashes,
/// no trailing separator, in one case.
pub(crate) fn windows_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let text = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
    };
    text.trim_end_matches('\\').to_lowercase()
}

/// Whether the Windows path `executable` lies inside one of the install
/// folders `roots`, compared as Windows compares paths. A `..` step never
/// counts.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_in_install(executable: &Path, roots: &[PathBuf]) -> bool {
    let key = windows_key(executable);
    !key.split('\\').any(|part| part == "..")
        && roots.iter().any(|root| {
            let root = windows_key(root);
            !root.is_empty()
                && key.len() > root.len() + 1
                && key.starts_with(&root)
                && key[root.len()..].starts_with('\\')
        })
}

/// Whether the Windows path `executable` is where Google's installer
/// (`install.ps1`) puts the CLI: `<local_app_data>\agy\bin\agy.exe`,
/// compared as Windows compares paths. A `..` step never counts. Google
/// signs other programs too, so the signature alone could be met by one of
/// them renamed `agy.exe`; like the desktop app's install folder, the
/// location narrows that to a program already running as this user, which
/// Windows does not isolate from the user's other programs anyway.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_agy_install(executable: &Path, local_app_data: &Path) -> bool {
    let key = windows_key(executable);
    let root = windows_key(local_app_data);
    !root.is_empty()
        && !key.split('\\').any(|part| part == "..")
        && key == format!("{root}\\agy\\bin\\agy.exe")
}

/// The `cmd` Antigravity started for the managed hook `command`.
pub(super) fn windows_hook_shell(
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    command: &str,
) -> Option<ProcessInfo> {
    let shell = table
        .process(pid)
        .filter(|p| p.uid == uid && !table.zombie(p.pid))?;
    let exe = table.executable(pid)?;
    if !windows_cmd().is_some_and(|cmd| same_path(Platform::Windows, &exe, &cmd)) {
        return None;
    }
    let line = table.command_line(pid);
    let expected = windows_argv(&format!("cmd /s /c \"{command}\""));
    (line.environment.is_some()
        && line.arguments == expected
        && line.var(TOOL_COMMAND_VAR).is_none()
        && line.var("ANTIGRAVITY_SOURCE_METADATA").is_none())
    .then_some(shell)
}

/// A Windows command line split as `CommandLineToArgvW` splits it, which is
/// how the process table reads another process's arguments. The program
/// name ends at the next quote if it starts with one, else at whitespace;
/// the rest follow the documented backslash and quote rules, including a
/// tripled quote inside a quoted argument.
pub(crate) fn windows_argv(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let (program, mut i) = parse_program(&chars);
    let mut args = vec![program];
    i = skip_ws(&chars, i);
    if i >= chars.len() {
        return args;
    }
    let mut state = ArgvState::default();
    while i < chars.len() {
        match state.step(&chars, &mut i, &mut args) {
            StepResult::Continue => {}
            StepResult::Done => return args,
        }
    }
    args.push(state.current);
    args
}

enum StepResult {
    Continue,
    Done,
}

#[derive(Default)]
struct ArgvState {
    current: String,
    quotes: u32,
    backslashes: usize,
}

impl ArgvState {
    fn step(&mut self, chars: &[char], i: &mut usize, args: &mut Vec<String>) -> StepResult {
        let c = chars[*i];
        if (c == ' ' || c == '\t') && self.quotes == 0 {
            args.push(std::mem::take(&mut self.current));
            self.backslashes = 0;
            *i = skip_ws(chars, *i);
            return if *i >= chars.len() {
                StepResult::Done
            } else {
                StepResult::Continue
            };
        }
        if c == '\\' {
            self.current.push('\\');
            self.backslashes += 1;
            *i += 1;
            return StepResult::Continue;
        }
        if c == '"' {
            self.handle_quote(chars, i);
            return StepResult::Continue;
        }
        self.current.push(c);
        self.backslashes = 0;
        *i += 1;
        StepResult::Continue
    }

    fn handle_quote(&mut self, chars: &[char], i: &mut usize) {
        let pops = self.backslashes / 2;
        if self.backslashes % 2 == 0 {
            for _ in 0..pops {
                self.current.pop();
            }
            self.quotes += 1;
        } else {
            for _ in 0..pops + 1 {
                self.current.pop();
            }
            self.current.push('"');
        }
        *i += 1;
        self.backslashes = 0;
        while *i < chars.len() && chars[*i] == '"' {
            self.quotes += 1;
            if self.quotes == 3 {
                self.current.push('"');
                self.quotes = 0;
            }
            *i += 1;
        }
        if self.quotes == 2 {
            self.quotes = 0;
        }
    }
}

fn parse_program(chars: &[char]) -> (String, usize) {
    let mut program = String::new();
    let mut i = 0;
    if chars.first() == Some(&'"') {
        i = 1;
        while i < chars.len() && chars[i] != '"' {
            program.push(chars[i]);
            i += 1;
        }
        i += 1;
    } else {
        while i < chars.len() && chars[i] != ' ' && chars[i] != '\t' {
            program.push(chars[i]);
            i += 1;
        }
    }
    (program, i)
}

fn skip_ws(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    i
}
