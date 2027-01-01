//! Word-by-word scanning for flags, credentials, and nested shell commands.

use super::fields::{assignments, headers};
use super::values::{
    after_colon, attached, closing_quote, ends_command, hide_word, port_like, push_value,
    quote_region_ends, quoted_bytes, sensitive, split_words, Word,
};
use std::ops::Range;

/// Programs whose `-p` takes no value (`mkdir -p`, `git add -p`): the word
/// after it is an ordinary argument.
const FLAG_DASH_P: [&str; 10] = [
    "mkdir", "cp", "mv", "install", "rsync", "git", "tar", "netstat", "patch", "ls",
];

/// Programs whose `-p` names a package or plugin, never a password.
const PACKAGE_DASH_P: [&str; 3] = ["cargo", "rustup", "pytest"];

/// Programs whose `-p` is a port or a process id: a number after it stays.
const PORT_DASH_P: [&str; 11] = [
    "ssh",
    "ps",
    "lsof",
    "strace",
    "nc",
    "ncat",
    "psql",
    "pg_dump",
    "pg_restore",
    "pidstat",
    "top",
];

/// Container tools: their `-p` is a port or a project unless the command
/// logs in.
const CONTAINER_TOOLS: [&str; 5] = ["docker", "podman", "nerdctl", "helm", "oras"];

/// Programs whose quoted argument may be a command of its own
/// (`ssh host 'redis-cli -a …'`).
const QUOTED_COMMAND: [&str; 3] = ["ssh", "eval", "watch"];

/// Programs that carry another command: shells and remote runners.
const RUNNERS: [&str; 13] = [
    "sh", "bash", "zsh", "dash", "ksh", "ash", "fish", "mksh", "busybox", "ssh", "eval", "watch",
    "su",
];

/// Words that only wrap the program that follows.
const WRAPPERS: [&str; 8] = [
    "sudo", "env", "exec", "time", "nice", "nohup", "command", "xargs",
];

/// What a pending flag or header does to the next word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// Hides it.
    Value,
    /// Hides it unless it is a port or a process id (`ssh -p 22`).
    UnlessNumber,
    /// Hides what follows its `:` (`-u user:pass`).
    AfterColon,
    /// Hides it unless it is a flag: a word that may name a credential
    /// (`password`) may just as well be a file name (`-o password -u …`).
    Named,
}

struct WordScanner<'a> {
    next: Option<Next>,
    /// Every program the current command may run (`docker exec db sh -c
    /// 'mysql …'` runs docker, sh and mysql), and whether it logs in. A
    /// password rule applies if any of them matches; an exemption needs all.
    programs: Vec<String>,
    logs_in: bool,
    /// Whether the current command sets a secret (`gh secret set`) or a
    /// setting (`aws configure set`, `npm config set`).
    sets_secret: bool,
    sets_value: bool,
    new_segment: bool,
    /// A boundary inside a quoted argument (`mysql -c 'true; git' -pX`)
    /// starts another program without ending the outer command.
    quoted_boundary: bool,
    previous_end: usize,
    previous_core: &'a str,
}

impl<'a> WordScanner<'a> {
    fn new() -> Self {
        Self {
            next: None,
            programs: Vec::new(),
            logs_in: false,
            sets_secret: false,
            sets_value: false,
            new_segment: true,
            quoted_boundary: false,
            previous_end: 0,
            previous_core: "",
        }
    }

    fn starts_nested(&self, raw: &str, script: bool) -> bool {
        let quoted = raw.starts_with(['"', '\'']);
        let quoted_command = script
            || (quoted
                && self
                    .programs
                    .iter()
                    .any(|p| QUOTED_COMMAND.contains(&p.as_str())));
        raw.starts_with(['(', '`']) || raw.starts_with("$(") || quoted_command
    }

    fn consume_pending(
        &mut self,
        text: &str,
        word: &Word,
        raw: &str,
        core: &str,
        hard: usize,
        spans: &mut Vec<Range<usize>>,
    ) -> bool {
        // A long option right after a flag means the flag took no value:
        // read it as a flag in its own right. A short one may be the value
        // (`--password -hunter2`).
        let Some(pending) = self
            .next
            .take()
            .filter(|pending| *pending == Next::Named || !raw.starts_with("--"))
        else {
            return false;
        };
        match pending {
            Next::AfterColon => after_colon(text, word, word.range.start, hard, spans),
            Next::UnlessNumber if port_like(core) || raw.starts_with('-') => {}
            Next::Value | Next::UnlessNumber | Next::Named => hide_word(text, word, spans),
        }
        // A word that may name a credential (`password`) may be a file
        // name too: a flag after it is hidden as the possible password
        // and still read as a flag (`-o password -u admin:pw`).
        if pending == Next::Named && raw.starts_with('-') {
            return false;
        }
        // A value is never a program.
        self.new_segment = false;
        true
    }

    fn track_program(
        &mut self,
        core: &str,
        lower: &str,
        raw: &str,
        starts_nested: bool,
        quoted_end: bool,
    ) {
        if self.new_segment || starts_nested {
            let candidate = lower.rsplit('/').next().unwrap_or_default().to_string();
            let assignment = core.contains('=') && !core.starts_with('-');
            if !assignment && !WRAPPERS.contains(&candidate.as_str()) && !candidate.is_empty() {
                if self.new_segment && !self.quoted_boundary {
                    self.programs.clear();
                    self.logs_in = false;
                    self.sets_secret = false;
                    self.sets_value = false;
                }
                self.programs.push(candidate);
                self.new_segment = false;
                self.quoted_boundary = false;
            }
        }
        if lower == "login" {
            self.logs_in = true;
        }
        if matches!(lower, "secret" | "secrets") {
            self.sets_secret = true;
        }
        if matches!(lower, "set" | "config" | "configure") {
            self.sets_value = true;
        }
        if raw.ends_with(';') || matches!(raw, "&&" | "||" | "|" | ";" | "&") || raw.ends_with("&&")
        {
            self.new_segment = true;
            self.quoted_boundary = quoted_end;
        }
    }

    fn is_secret_flag(&self, lower: &str) -> bool {
        let boolean = lower.starts_with("--no-") || lower.starts_with("--with-");
        (lower.starts_with("--") && !lower.contains('=') && !boolean && sensitive(lower))
            || lower == "bearer"
            || (lower == "-a" && self.programs.iter().any(|p| p == "redis-cli"))
            // `gh secret set NAME --body VALUE`
            || (self.sets_secret && matches!(lower, "--body" | "-b" | "--value"))
    }

    fn attached_secret_skip(&self, lower: &str, core_len: usize) -> Option<usize> {
        // `gh secret set NAME --body=VALUE` or `-bVALUE`.
        if !self.sets_secret {
            return None;
        }
        ["--body=", "--value="]
            .iter()
            .find(|flag| lower.starts_with(*flag))
            .map(|flag| flag.len())
            .or((lower.starts_with("-b") && core_len > 2).then_some(2))
    }

    fn apply_attached_dash_p(
        &self,
        text: &str,
        word: &Word,
        core: &str,
        hard: usize,
        spans: &mut Vec<Range<usize>>,
    ) {
        let hides = match dash_p(&self.programs, self.logs_in) {
            Some(Next::UnlessNumber) => !port_like(&core[2..]),
            Some(_) => true,
            None => false,
        };
        if hides {
            let (span, single) = attached(text, word, word.core.start + 2, hard);
            push_value(text, span, single, spans);
        }
    }

    fn apply_flag_rules(
        &mut self,
        text: &str,
        word: &Word,
        core: &str,
        lower: &str,
        hard: usize,
        spans: &mut Vec<Range<usize>>,
    ) {
        if self.is_secret_flag(lower) {
            self.next = Some(Next::Value);
        } else if let Some(skip) = self.attached_secret_skip(lower, core.len()) {
            let (span, single) = attached(text, word, word.core.start + skip, hard);
            push_value(text, span, single, spans);
        } else if secret_name(core, self.sets_value) {
            // `aws configure set aws_secret_access_key VALUE`,
            // `npm config set //host/:_authToken VALUE`, a netrc's
            // `password VALUE`: a credential's name, then its value.
            self.next = Some(Next::Named);
        } else if core == "-p" {
            self.next = dash_p(&self.programs, self.logs_in);
        } else if matches!(lower, "-u" | "--user" | "--proxy-user") {
            self.next = Some(Next::AfterColon);
        } else if let Some(value) = ["--user=", "--proxy-user="]
            .iter()
            .find(|flag| lower.starts_with(*flag))
            .map(|flag| word.core.start + flag.len())
        {
            after_colon(text, word, value, hard, spans);
        } else if lower.starts_with("-u") && !lower.starts_with("--") && core.len() > 2 {
            after_colon(text, word, word.core.start + 2, hard, spans);
        } else if core.len() > 2 && core.starts_with("-p") && !core.starts_with("--") {
            self.apply_attached_dash_p(text, word, core, hard, spans);
        }
    }
}

fn word_hard_limit(text: &str, word: &Word, region_ends: &[usize]) -> usize {
    let bytes = text.as_bytes();
    // No value runs past the close of the quote this word sits in
    // (`bash -c 'curl -u admin:pw' ; rm …`), unless the word's own
    // quote closes inside it and the word goes on (`"TOKEN=abc"def`).
    let opener = matches!(bytes[word.range.start], b'"' | b'\'')
        && region_ends[word.range.start] == closing_quote(text, word.range.start);
    let joined = opener
        && bytes
            .get(region_ends[word.range.start] + 1)
            .is_some_and(|b| {
                !b.is_ascii_whitespace() && !matches!(b, b';' | b'|' | b'&' | b')' | b'<' | b'>')
            });
    if joined {
        text.len()
    } else {
        region_ends[word.range.start]
    }
}

/// Assignments, flags and headers, word by word.
pub(super) fn words(text: &str, spans: &mut Vec<Range<usize>>) {
    let words = split_words(text);
    let quoted_map = quoted_bytes(text);
    let region_ends = quote_region_ends(text);
    let mut state = WordScanner::new();
    for (index, word) in words.iter().enumerate() {
        let core = &text[word.core.clone()];
        let lower = core.to_ascii_lowercase();
        let raw = &text[word.range.clone()];
        let hard = word_hard_limit(text, word, &region_ends);
        // A quoted script after a `-c`-style flag (`bash -c '…'`,
        // `docker exec db bash --noprofile -c '…'`, `python -c '…'`), or a
        // quoted remote command (`ssh host '…'`), is read as a command too.
        let script = raw.starts_with(['"', '\'']) && script_flag(state.previous_core);
        let starts_nested = state.starts_nested(raw, script);
        state.previous_core = core;
        if ends_command(state.previous_end..word.range.start, text, &quoted_map) {
            state.new_segment = true;
            // A flag at a line's end took no value.
            state.next = None;
        }
        state.previous_end = word.range.end;

        if state.consume_pending(text, word, raw, core, hard, spans) {
            continue;
        }
        // `--` ends a program's options: what follows may be another
        // command (`kubectl exec pod -- mysql -p …`).
        if raw == "--" {
            state.new_segment = true;
            continue;
        }
        state.track_program(
            core,
            &lower,
            raw,
            starts_nested,
            quoted_map[word.range.end - 1],
        );
        assignments(text, word, script, hard, spans);
        headers(text, word, &words[index + 1..], spans);
        state.apply_flag_rules(text, word, core, &lower, hard, spans);
    }
}

/// Whether `core` ends in a credential's name that a value follows as the
/// next word: the word `password`, or, in a command that sets something
/// (`sets`), an identifier such as `aws_secret_access_key` or `_authToken`.
fn secret_name(core: &str, sets: bool) -> bool {
    let start = core
        .bytes()
        .rposition(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
        .map_or(0, |i| i + 1);
    let name = &core[start..];
    // An assignment is `assignments`'; `$NAME` refers to a secret, it does
    // not name the next word.
    if core.contains('=') || core[..start].ends_with(['$', '{']) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), "password" | "passwd")
        || (sets && name.contains('_') && name.len() > 4 && sensitive(name))
        || (sets && start > 0 && core.as_bytes()[start - 1] == b':' && sensitive(name))
}

/// Whether `core` is a shell's flag whose next word is a script
/// (`-c`, `-lc`, `-ec`).
pub(super) fn script_flag(core: &str) -> bool {
    core.len() >= 2
        && core.starts_with('-')
        && !core.starts_with("--")
        && core.ends_with('c')
        && core[1..].bytes().all(|b| b.is_ascii_lowercase())
}

/// What `-p` does to the next word in a command that may run `programs`.
/// It is hidden unless, for every one of them, `-p` takes no value or
/// names a package, a container tool's command does not log in, or the
/// value is a port or process id.
fn dash_p(programs: &[String], logs_in: bool) -> Option<Next> {
    let one = |p: &str| match p {
        p if FLAG_DASH_P.contains(&p) || PACKAGE_DASH_P.contains(&p) => None,
        p if CONTAINER_TOOLS.contains(&p) && !logs_in => None,
        p if PORT_DASH_P.contains(&p) => Some(Next::UnlessNumber),
        // A number may be a password too (`docker login -p 123456`).
        _ => Some(Next::Value),
    };
    // A shell or remote runner only carries the command whose `-p` it is
    // (`bash -lc 'cargo test -p x'`), unless it is all there is.
    let carried: Vec<&String> = programs
        .iter()
        .filter(|p| !RUNNERS.contains(&p.as_str()))
        .collect();
    let considered: Vec<&String> = if carried.is_empty() {
        programs.iter().collect()
    } else {
        carried
    };
    let each: Vec<Option<Next>> = considered.iter().map(|p| one(p)).collect();
    if each.is_empty() || each.contains(&Some(Next::Value)) {
        Some(Next::Value)
    } else if each.contains(&Some(Next::UnlessNumber)) {
        Some(Next::UnlessNumber)
    } else {
        None
    }
}
