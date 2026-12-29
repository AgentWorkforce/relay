//! Whether a shell command runs one of Agent Relay's programs.
//!
//! Only the places a shell takes a program from count: a search for
//! `agent-relay`, a commit message or a folder of that name runs none.

/// Words that run the program after them, past their own flags and numbers.
const WRAPPERS: [&str; 20] = [
    "!",
    "{",
    "caffeinate",
    "command",
    "do",
    "elif",
    "else",
    "env",
    "exec",
    "if",
    "nice",
    "nohup",
    "npx",
    "sudo",
    "then",
    "time",
    "timeout",
    "until",
    "while",
    "xargs",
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

/// What is around a substitution or a subshell, to return to when it ends.
struct Outer {
    in_backticks: bool,
    in_double: bool,
    word: String,
    next: Next,
    redirected: bool,
}

/// Which word of a simple command comes next.
#[derive(Default)]
enum Next {
    #[default]
    Program,
    /// The program a wrapper runs, or a flag of the wrapper.
    Wrapped,
    Argument,
    /// An argument of a shell, and whether it is a script to run.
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
    /// The next word is a file, not part of the command.
    redirected: bool,
    /// The words that end the heredocs whose text starts on the next line.
    heredocs: Vec<String>,
    found: bool,
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

impl Scan {
    fn char(&mut self, c: char, rest: &mut Chars) {
        match c {
            '\'' if !self.in_double => self.in_single = !self.in_single,
            _ if self.in_single => self.word.push(c),
            '\\' => self.escape(rest),
            '"' => self.in_double = !self.in_double,
            '$' if rest.next_if_eq(&'(').is_some() => self.enter(false),
            '`' => self.backtick(),
            _ if self.in_double => self.word.push(c),
            _ => self.unquoted(c, rest),
        }
    }

    fn unquoted(&mut self, c: char, rest: &mut Chars) {
        match c {
            '#' if self.word.is_empty() => while rest.next_if(|next| *next != '\n').is_some() {},
            '\n' => self.end_line(rest),
            '<' | '>' => self.redirect(c, rest),
            '&' if rest.next_if_eq(&'>').is_some() => self.redirect('>', rest),
            ')' => self.close(),
            '(' => {
                self.end_word();
                self.next = Next::Argument;
                self.enter(false);
            }
            ';' | '|' | '&' => self.end_command(),
            _ if c.is_whitespace() => self.end_word(),
            _ => self.word.push(c),
        }
    }

    /// The character after a backslash is itself. A line that ends in one goes
    /// on, and one before a letter is part of a Windows path.
    fn escape(&mut self, rest: &mut Chars) {
        if rest.next_if_eq(&'\n').is_none() {
            let next = rest.next_if(|next| !next.is_alphanumeric());
            self.word.push(next.unwrap_or('\\'));
        }
    }

    /// Ends a line, and passes over the heredocs that follow it.
    fn end_line(&mut self, rest: &mut Chars) {
        self.end_command();
        for end in std::mem::take(&mut self.heredocs) {
            while next_line(rest).is_some_and(|line| line.trim_start_matches('\t') != end) {}
        }
    }

    /// `<`, `>`, `>>`, `>&`, `<<` or `<<<`, whose next word is no argument.
    fn redirect(&mut self, c: char, rest: &mut Chars) {
        self.end_word();
        let mut operator = String::from(c);
        while let Some(next) = rest.next_if(|next| "<>&".contains(*next)) {
            operator.push(next);
        }
        if operator != "<<" {
            self.redirected = true;
            return;
        }
        while rest.next_if(|next| matches!(next, ' ' | '-')).is_some() {}
        let mut end = String::new();
        while let Some(next) = rest.next_if(|next| !next.is_whitespace() && !";|&)".contains(*next))
        {
            end.push(next);
        }
        self.heredocs.push(end.replace(['\'', '"', '\\'], ""));
    }

    fn enter(&mut self, in_backticks: bool) {
        self.outer.push(Outer {
            in_backticks,
            in_double: std::mem::take(&mut self.in_double),
            word: std::mem::take(&mut self.word),
            next: std::mem::take(&mut self.next),
            redirected: std::mem::take(&mut self.redirected),
        });
    }

    fn backtick(&mut self) {
        match self.outer.last() {
            Some(outer) if outer.in_backticks => self.close(),
            _ => self.enter(true),
        }
    }

    /// Ends a substitution, whose result is part of the word around it, or a
    /// subshell.
    fn close(&mut self) {
        self.end_command();
        if let Some(outer) = self.outer.pop() {
            self.in_double = outer.in_double;
            self.word = outer.word + "$";
            self.next = outer.next;
            self.redirected = outer.redirected;
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        self.next = Next::Program;
        self.redirected = false;
    }

    fn end_word(&mut self) {
        if self.word.is_empty() {
            return;
        }
        let word = std::mem::take(&mut self.word);
        if std::mem::take(&mut self.redirected) {
            return;
        }
        self.found |= is_socket(&word);
        self.next = match std::mem::take(&mut self.next) {
            Next::Argument => Next::Argument,
            Next::ShellArgument { script: true } => {
                self.found |= calls_relay(&word);
                Next::Argument
            }
            Next::ShellArgument { script: false } => Next::ShellArgument {
                script: word.starts_with('-') && !word.starts_with("--") && word.contains('c'),
            },
            next @ (Next::Program | Next::Wrapped) => match assigned(&word) {
                // What a variable holds is run through it.
                Some(value) => {
                    self.found |= is_relay_program(value);
                    next
                }
                None if matches!(next, Next::Wrapped) && is_setting(&word) => next,
                None => self.program(&word),
            },
        };
    }

    fn program(&mut self, word: &str) -> Next {
        self.found |= is_relay_program(word);
        let name = file_name(word);
        if WRAPPERS.contains(&name) {
            Next::Wrapped
        } else if SHELLS.contains(&name) || name == "eval" {
            Next::ShellArgument {
                script: name == "eval",
            }
        } else {
            Next::Argument
        }
    }
}

/// The rest of the line. None at the end of the command.
fn next_line(rest: &mut Chars) -> Option<String> {
    rest.peek()?;
    Some(rest.by_ref().take_while(|c| *c != '\n').collect())
}

fn is_relay_program(word: &str) -> bool {
    let name = file_name(word).to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    matches!(name, "agent-relay" | "agent relay helper")
        || (name.starts_with("agent-relay-") && !name.contains('.'))
}

fn file_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

fn is_socket(word: &str) -> bool {
    word.contains(['/', '\\']) && file_name(word) == "relay.sock"
}

/// The value of a `NAME=value` word.
fn assigned(word: &str) -> Option<&str> {
    let (name, value) = word.split_once('=')?;
    let is_name = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    is_name.then_some(value)
}

/// A wrapper's own flag or number, or the variable or signal a flag names.
fn is_setting(word: &str) -> bool {
    word == "{}"
        || word.starts_with(|c: char| c == '-' || c.is_ascii_digit())
        || word
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b"_0123456789".contains(&b))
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
            "cd /tmp && \\\n  agent-relay-probe whoami",
            "agent-relay-probe \\\n  whoami",
            "# don't wait\nagent-relay-probe whoami",
            "cat > /tmp/m <<'EOF'\nit's done\nEOF\nagent-relay-probe send --body-file /tmp/m",
            "agent-relay-probe send --body \"$(cat <<EOF\nhi\nEOF\n)\"",
            "P=/opt/bin/agent-relay-probe; \"$P\" whoami",
            "eval \"cd /tmp && agent-relay-probe whoami\"",
            "ls | xargs -I {} agent-relay-probe send --to {}",
            "> /tmp/out agent-relay-probe whoami 2>&1",
            "npm test > /tmp/log 2>&1; agent-relay-probe whoami",
            "cat <<< hi; agent-relay-probe whoami",
            "ROOT=$(pwd) agent-relay-probe whoami",
            "ROOT=`pwd` agent-relay-probe whoami",
            "\"$(dirname \"$0\")/agent-relay-probe\" whoami",
            "> \"$(mktemp)\" agent-relay-probe whoami",
            "(cd /tmp); agent-relay-probe whoami",
            "echo $( (cd /tmp; ls) ; agent-relay-probe whoami)",
            "case $x in a) agent-relay-probe whoami;; esac",
            "env -u HOME agent-relay-probe whoami",
            "timeout --signal TERM 5 agent-relay-probe whoami",
            "bash -cl 'agent-relay-probe whoami'",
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
            "git commit -m \"$(date) agent-relay-probe\"",
            "echo $( (ls) ) agent-relay-probe",
            "./agent-relay-tools/run.sh",
            "./agent-relay-build.sh",
            "npm test &> agent-relay-test",
            "git commit -F - <<'EOF'\nfix\n\nagent-relay-probe: it's fixed\nEOF",
            "cat > README.md <<-EOF\n\tagent-relay-probe whoami\n\tEOF\necho done",
            "ls # agent-relay-probe; agent-relay-probe",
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
            "cat <<",
            "cat <<EOF\nagent-relay-probe",
        ] {
            assert!(!calls_relay(command), "{command}");
        }
    }
}
