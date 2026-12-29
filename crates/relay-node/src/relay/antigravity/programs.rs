//! Whether a shell command runs one of Agent Relay's programs.
//!
//! Only the places a shell takes a program from count: a search for
//! `agent-relay`, a commit message or a folder of that name runs none.

/// Words that run the program after them, past their own flags and numbers.
const WRAPPERS: [&str; 20] = [
    "!", "{", "command", "do", "elif", "else", "env", "eval", "exec", "if", "nice", "nohup", "npx",
    "sudo", "then", "time", "timeout", "until", "while", "xargs",
];
const SHELLS: [&str; 5] = ["bash", "dash", "fish", "sh", "zsh"];

/// Whether `command` runs an Agent Relay program or names its socket.
pub(super) fn calls_relay(command: &str) -> bool {
    let mut scan = Scan::default();
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        scan.char(c, &mut chars);
    }
    scan.end_word();
    scan.found
}

/// What a substitution returns to when it ends.
enum Outer {
    Parenthesis { in_double: bool },
    Backtick { in_double: bool },
}

/// Which word of a simple command comes next.
#[derive(Default)]
enum Next {
    #[default]
    Program,
    /// The program a wrapper runs, or a flag of the wrapper.
    Wrapped,
    Argument,
    /// An argument of a shell, and whether the last one was its `-c`.
    ShellArgument {
        script: bool,
    },
}

#[derive(Default)]
struct Scan {
    word: String,
    next: Next,
    in_single: bool,
    in_double: bool,
    outer: Vec<Outer>,
    found: bool,
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

impl Scan {
    fn char(&mut self, c: char, rest: &mut Chars) {
        match c {
            '\'' if !self.in_double => self.in_single = !self.in_single,
            _ if self.in_single => self.word.push(c),
            '\\' => self
                .word
                .push(rest.next_if(|next| !next.is_alphanumeric()).unwrap_or('\\')),
            '"' => self.in_double = !self.in_double,
            '$' if rest.next_if_eq(&'(').is_some() => {
                let in_double = self.in_double;
                self.substitute(Outer::Parenthesis { in_double });
            }
            '`' => self.backtick(),
            _ if self.in_double => self.word.push(c),
            ')' => self.close(),
            ';' | '|' | '&' | '(' | '\n' => self.end_command(),
            _ if c.is_whitespace() || matches!(c, '<' | '>') => self.end_word(),
            _ => self.word.push(c),
        }
    }

    fn substitute(&mut self, outer: Outer) {
        self.end_command();
        self.outer.push(outer);
        self.in_double = false;
    }

    fn backtick(&mut self) {
        match self.outer.last() {
            Some(Outer::Backtick { .. }) => self.close(),
            _ => self.substitute(Outer::Backtick {
                in_double: self.in_double,
            }),
        }
    }

    /// Ends a substitution, whose result is part of an outer word, or a
    /// subshell.
    fn close(&mut self) {
        self.end_command();
        if let Some(Outer::Parenthesis { in_double } | Outer::Backtick { in_double }) =
            self.outer.pop()
        {
            self.in_double = in_double;
            self.next = Next::Argument;
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        self.next = Next::Program;
    }

    fn end_word(&mut self) {
        if self.word.is_empty() {
            return;
        }
        let word = std::mem::take(&mut self.word);
        self.found |= is_socket(&word);
        self.next = match std::mem::take(&mut self.next) {
            Next::Argument => Next::Argument,
            Next::ShellArgument { script: true } => {
                self.found |= calls_relay(&word);
                Next::Argument
            }
            Next::ShellArgument { script: false } => Next::ShellArgument {
                script: word.starts_with('-') && !word.starts_with("--") && word.ends_with('c'),
            },
            Next::Program if is_assignment(&word) => Next::Program,
            Next::Wrapped if is_assignment(&word) || is_setting(&word) => Next::Wrapped,
            Next::Program | Next::Wrapped => self.program(&word),
        };
    }

    fn program(&mut self, word: &str) -> Next {
        let name = file_name(word).to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        self.found |= matches!(name, "agent-relay" | "agent relay helper")
            || name.starts_with("agent-relay-");
        if WRAPPERS.contains(&name) {
            Next::Wrapped
        } else if SHELLS.contains(&name) {
            Next::ShellArgument { script: false }
        } else {
            Next::Argument
        }
    }
}

fn file_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

fn is_socket(word: &str) -> bool {
    word.contains(['/', '\\']) && file_name(word) == "relay.sock"
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// A wrapper's own flag or number.
fn is_setting(word: &str) -> bool {
    word.starts_with(|c: char| c == '-' || c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::calls_relay;

    #[test]
    fn a_command_that_runs_a_relay_program_is_found() {
        for command in [
            "agent-relay-probe whoami",
            "/Users/me/.agentworkforce/desktop/bin/agent-relay-probe-app send",
            "'/Applications/Agent Relay.app/Contents/Helpers/Agent Relay Helper' whoami",
            r"/Applications/Agent\ Relay.app/Contents/Helpers/Agent\ Relay\ Helper whoami",
            "cd /tmp && agent-relay-probe whoami; echo done",
            "sleep 5\nagent-relay-probe whoami",
            "x=$(agent-relay-probe whoami)",
            "echo \"I am $(agent-relay-probe whoami | jq -r .name) here\"",
            "echo `agent-relay-probe whoami`",
            "A=1 B=2 agent-relay-probe whoami",
            "timeout 5 agent-relay-probe whoami",
            "exec env -i X=1 agent-relay-probe whoami",
            "while true; do agent-relay-probe whoami; done",
            "bash -lc 'cd /tmp && agent-relay-probe whoami'",
            "(agent-relay-probe whoami)",
            "curl --unix-socket ~/com.agentrelay.desktop/run/relay.sock http://x/whoami",
            "curl --unix-socket=\"$HOME/run/relay.sock\" http://x/whoami",
        ] {
            assert!(calls_relay(command), "{command}");
        }
    }

    #[test]
    fn a_command_that_only_mentions_relay_is_not() {
        for command in [
            "",
            "ls -la",
            "ls /Users/agentrelay/Projects",
            "cd ~/Projects/agent-relay && npm test",
            "git log --grep=agent-relay-node",
            "git commit -m 'fix agent-relay-probe; agent-relay-node too'",
            "git commit -m \"fix (agent-relay-probe)\"",
            "grep -rn agent-relay-probe src | head",
            "grep relay.sock src/main.rs",
            "echo $(git describe) agent-relay-node",
            "./agent-relay-tools/run.sh",
            "git clone https://github.com/agent-relay/x.git",
        ] {
            assert!(!calls_relay(command), "{command}");
        }
    }

    #[test]
    fn unfinished_quotes_and_substitutions_end_the_scan() {
        for command in [
            "echo 'agent-relay",
            "echo \"$(",
            ")))",
            "`",
            "\\",
            "bash -c",
        ] {
            assert!(!calls_relay(command), "{command}");
        }
    }
}
