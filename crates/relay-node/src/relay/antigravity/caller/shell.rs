//! Shell command parsing and hook-helper invocation detection.

use crate::relay::process::ProcessTable;
use std::path::Path;

/// Marks a redirection the shell acts on, to tell it from quoted text.
const REDIRECTS: char = '\u{1}';

/// The command in the arguments of a PowerShell that the desktop app's
/// `run_command` started.
pub(super) fn powershell_command(arguments: &[String]) -> Option<&str> {
    const SETUP: &str = "try { $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
        [Console]::OutputEncoding = $OutputEncoding } catch {}; ";
    match arguments {
        [_, flag, script] if flag == "-Command" => script.strip_prefix(SETUP),
        _ => None,
    }
}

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

#[derive(Default)]
struct QuoteState {
    single: bool,
    double: bool,
    escaped: bool,
}

impl QuoteState {
    fn is_bare(&self) -> bool {
        !self.single && !self.double && !self.escaped
    }

    fn consume(&mut self, ch: char) -> bool {
        if self.escaped {
            self.escaped = false;
            return true;
        }
        match ch {
            '\\' if !self.single => self.escaped = true,
            '\'' if !self.double => self.single = !self.single,
            '"' if !self.single => self.double = !self.double,
            _ => return false,
        }
        true
    }
}

/// The words of the last simple command in `script`, without its variable
/// assignments and redirections: the arguments a shell that replaces itself
/// with that command gives it. Expansions are left as written, so a command
/// that has any equals no process's arguments.
pub(super) fn last_command(script: &str) -> Option<Vec<String>> {
    let last = last_segment(script);
    extract_command_words(&last)
}

fn last_segment(script: &str) -> String {
    let script = script.trim_end_matches(|c: char| c.is_whitespace() || c == ';');
    let mut quotes = QuoteState::default();
    let mut last = String::new();
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        let bare = quotes.is_bare();
        if !quotes.consume(ch) && bare {
            if is_segment_break(ch, &last, chars.peek().copied()) {
                last.clear();
                continue;
            }
            if matches!(ch, '<' | '>') {
                last.push(REDIRECTS);
            }
        }
        last.push(ch);
    }
    last
}

fn is_segment_break(ch: char, last: &str, next: Option<char>) -> bool {
    match ch {
        ';' | '\n' | '|' => true,
        // Not the `&` of `2>&1` or `&>file`.
        '&' => !last.ends_with(['<', '>']) && next != Some('>'),
        _ => false,
    }
}

fn extract_command_words(segment: &str) -> Option<Vec<String>> {
    let mut words = shell_words::split(segment).ok()?.into_iter();
    let mut command = Vec::new();
    while let Some(word) = words.next() {
        if let Some((before, _)) = word.split_once(REDIRECTS) {
            // `> file` names its target in the next word, `>file` in this one.
            if word.ends_with(['<', '>', '&']) {
                words.next()?;
            }
            if before.chars().all(|c| c.is_ascii_digit() || c == '&') {
                continue;
            }
            command.push(before.to_owned());
            continue;
        }
        // Each of these gives way to the command after it.
        let prefix =
            is_env_assignment(&word) || matches!(word.as_str(), "exec" | "command" | "env");
        if !(command.is_empty() && prefix) {
            command.push(word);
        }
    }
    (!command.is_empty()).then_some(command)
}

fn is_env_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn is_redirection_step(word: &str) -> Option<usize> {
    let op = word.trim_start_matches(|c: char| c.is_ascii_digit());
    if !op.starts_with('<') && !op.starts_with('>') {
        return None;
    }
    // Skip `<file` or `< file` leading redirections before the command word.
    Some(
        if matches!(op, "<" | ">" | ">>" | "<<<" | "<>" | "<&" | ">&") {
            2
        } else {
            1
        },
    )
}

/// Split a shell command line on unquoted `;`, `|`, `&`, or `\n` separators so
/// quoted text such as `echo 'antigravity-hook;test'` stays intact.
fn split_shell_segments(cmd: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut quotes = QuoteState::default();
    for (idx, ch) in cmd.char_indices() {
        let bare = quotes.is_bare();
        if !quotes.consume(ch) && bare && matches!(ch, ';' | '|' | '&' | '\n') {
            segments.push(&cmd[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    segments.push(&cmd[start..]);
    segments
}

pub(super) fn command_invokes_hook_helper(cmd: &str, helper_name: &str, event: &str) -> bool {
    if helper_name.is_empty() {
        return false;
    }
    split_shell_segments(cmd)
        .into_iter()
        .any(|segment| segment_invokes_hook_helper(segment, helper_name, event))
}

enum PrefixScan {
    Command(usize),
    ExecOrEval,
}

fn segment_invokes_hook_helper(segment: &str, helper_name: &str, event: &str) -> bool {
    let Ok(words) = shell_words::split(segment) else {
        // Unparseable shell syntax mentioning exec/eval or the hook subcommand fails closed.
        return segment.contains("antigravity-hook")
            || segment.contains("exec")
            || segment.contains("eval");
    };
    let idx = match skip_command_prefixes(&words) {
        PrefixScan::ExecOrEval => return true,
        PrefixScan::Command(idx) => idx,
    };
    let Some(prog) = words.get(idx) else {
        return false;
    };
    let prog_name = Path::new(prog)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let rest = &words[idx + 1..];
    let invokes_subcommand = rest.first().map(String::as_str) == Some("antigravity-hook")
        && rest.windows(2).any(|w| w[0] == "--event" && w[1] == event);
    invokes_subcommand && (prog_name == helper_name || prog.starts_with('$'))
}

fn skip_command_prefixes(words: &[String]) -> PrefixScan {
    let mut idx = 0;
    while idx < words.len() {
        let word = words[idx].as_str();
        if let Some(step) = is_redirection_step(word) {
            idx += step;
            continue;
        }
        // Any in-flight `exec`/`eval` in a sibling shell can replace the
        // shell so the spawned helper's direct parent is language_server.
        if word == "exec" || word == "eval" {
            return PrefixScan::ExecOrEval;
        }
        if word == "env" {
            idx = skip_env_options(words, idx + 1);
            continue;
        }
        if word == "command" || (word.contains('=') && !word.starts_with('/')) {
            idx += 1;
            continue;
        }
        break;
    }
    PrefixScan::Command(idx)
}

fn skip_env_options(words: &[String], mut idx: usize) -> usize {
    while idx < words.len() {
        let w = words[idx].as_str();
        if w == "-u" && idx + 1 < words.len() {
            idx += 2;
        } else if w.starts_with('-') || w.contains('=') {
            idx += 1;
        } else {
            break;
        }
    }
    idx
}
