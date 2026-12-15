//! Which build of Agent Relay a hook command in a shared settings file
//! belongs to (`outbound::Build`).
//!
//! Agent Relay, Agent Relay Dev and each profile build share the person's
//! agent settings (Claude Code's `settings.json`, Codex's `hooks.json`), so
//! each build's hook carries a marker after its subcommand and a build edits
//! only the hooks carrying its own:
//!
//! - Agent Relay: none (`<probe> <subcommand>`), as every release before
//!   profile builds wrote it.
//! - Agent Relay Dev: ` --dev`.
//! - a profile build: ` --profile=<its id> --socket <its session socket>`.
//!   The id is the build's identity, which stays the same when its socket
//!   moves (another `XDG_RUNTIME_DIR` or `TMPDIR`, or a path too long for a
//!   Unix socket), so refresh rewrites the socket in place and Off takes the
//!   hook out wherever it pointed. The socket points the hook at that
//!   build's core without reading any pointer file. A hook written before
//!   the id was added (` --socket <socket>` alone) is still the profile's
//!   while it names the socket the profile serves.
//!
//! An unmarked hook is Agent Relay's slot whatever executable it names: a
//! profile build released before the marker (an "Agent Relay Dev Helper" from
//! a coexisting site build, say) wrote its hook there in Agent Relay's place,
//! so Agent Relay treats it as a displaced copy of its own and replaces it,
//! and a profile build never touches it. A hook naming another build's socket
//! is that build's and is left alone.

use crate::relay::outbound::Build;
use std::path::Path;

/// The marker `build` appends to its hook's command; `socket` is the
/// session socket the build serves.
pub fn marker(build: &Build, socket: &Path) -> String {
    match build {
        Build::Production => String::new(),
        Build::Development => " --dev".into(),
        // One word, so an id starting with `-` is never read as an option.
        Build::Profile(id) => format!(" --profile={id} --socket {}", quoted(socket)),
    }
}

/// The hook command: `program` (already quoted) running `subcommand` with
/// `build`'s marker.
pub fn command(program: &str, subcommand: &str, build: &Build, socket: &Path) -> String {
    format!("{program} {subcommand}{}", marker(build, socket))
}

/// Who a hook command belongs to, from its marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    /// No marker: Agent Relay's slot.
    Production,
    Development,
    /// The profile build with this id (`--profile=<id>`).
    Profile(String),
    /// A profile build's hook from before the id was added: only the
    /// session socket it names, as written.
    Socket(String),
}

/// `command`'s owner, the socket it names (as written) and the command
/// without its marker.
fn parse(command: &str) -> (Owner, Option<&str>, &str) {
    let command = command.trim();
    if let Some(body) = command.strip_suffix(" --dev") {
        return (Owner::Development, None, body.trim_end());
    }
    if let Some((body, socket)) = split_at_flag(command, " --socket ") {
        let socket = socket.trim();
        if !socket.is_empty() {
            let body = body.trim_end();
            if let Some((rest, id)) = body.rsplit_once(" --profile=") {
                if !id.is_empty() && !id.contains(char::is_whitespace) {
                    return (
                        Owner::Profile(id.to_string()),
                        Some(socket),
                        rest.trim_end(),
                    );
                }
            }
            return (Owner::Socket(socket.to_string()), Some(socket), body);
        }
    }
    (Owner::Production, None, command)
}

/// `command` split around the last `flag` (spaces included) that stands
/// outside quoted text, so a quoted socket path that itself contains the
/// flag is kept whole as the flag's argument rather than split inside.
fn split_at_flag<'a>(command: &'a str, flag: &str) -> Option<(&'a str, &'a str)> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut found = None;
    for (at, c) in command.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            None => {
                if command[at..].starts_with(flag) {
                    found = Some(at);
                }
                match c {
                    '\\' if cfg!(not(windows)) => escaped = true,
                    '\'' if cfg!(not(windows)) => quote = Some(c),
                    '"' => quote = Some(c),
                    _ => {}
                }
            }
            Some('"') => match c {
                '\\' if cfg!(not(windows)) => escaped = true,
                '"' => quote = None,
                _ => {}
            },
            Some(_) => {
                if c == '\'' {
                    quote = None;
                }
            }
        }
    }
    found.map(|at| (&command[..at], &command[at + flag.len()..]))
}

/// `command`'s owner and the command without its marker, so the caller can
/// check the subcommand.
pub fn owner(command: &str) -> (Owner, &str) {
    let (owner, _, body) = parse(command);
    (owner, body)
}

/// Whether `command` and `ours` (this build's own command) carry the same
/// build's marker, and `command` runs a subcommand `body_matches` accepts.
/// A profile build's hooks are matched by its id whatever socket they name
/// now; one from before the id was added is the profile's when it names
/// the socket `ours` does.
pub fn same_build(command: &str, ours: &str, body_matches: impl Fn(&str) -> bool) -> bool {
    let (theirs, their_socket, body) = parse(command);
    let (mine, my_socket, _) = parse(ours);
    body_matches(body)
        && match (&theirs, &mine) {
            // Compared as paths, not as written: a hook from a release that
            // quoted an apostrophe as `'\''` names the same socket as one
            // quoted `'"'"'` now, and stays this profile's to replace or
            // take out.
            (Owner::Socket(_), Owner::Profile(_)) => {
                their_socket.map(unquoted) == my_socket.map(unquoted)
            }
            _ => theirs == mine,
        }
}

/// The path a hook's socket word names, its shell quoting read: single
/// quotes, double quotes and backslash escapes, as `quoted` and earlier
/// releases wrote them.
#[cfg(not(windows))]
fn unquoted(word: &str) -> String {
    let mut path = String::new();
    let mut chars = word.chars();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '\'' | '"') => quote = Some(c),
            (Some(open), c) if c == open => quote = None,
            (None, '\\') => path.extend(chars.next()),
            (Some('"'), '\\') => match chars.next() {
                Some(next @ ('$' | '`' | '"' | '\\')) => path.push(next),
                Some(next) => path.extend(['\\', next]),
                None => path.push('\\'),
            },
            (_, c) => path.push(c),
        }
    }
    path
}

/// The path a hook's socket word names: `quoted` writes it in double quotes.
#[cfg(windows)]
fn unquoted(word: &str) -> String {
    word.trim_matches('"').to_string()
}

/// This build's own On/Off choice for one of its hooks, kept in its data
/// folder apart from the shared settings file. The hook's entries can be
/// taken out by another process (another setup tool rewriting the file), so
/// their absence alone cannot tell that from the person turning the hook
/// off: with the choice kept, a hook that is on and lost its entries is put
/// back, and one turned off stays off.
pub struct Desired(Option<std::path::PathBuf>);

impl Desired {
    /// The choice for `setting` of the build whose hook runs `command`,
    /// kept in `state_dir` under a name of that build's own; none is kept
    /// without one.
    pub fn new(state_dir: Option<&Path>, setting: &str, command: &str) -> Desired {
        let build = match owner(command).0 {
            Owner::Development => ".dev".to_string(),
            Owner::Profile(id) => format!(".{id}"),
            _ => String::new(),
        };
        Desired(state_dir.map(|dir| dir.join(format!("{setting}{build}.desired"))))
    }

    /// The choice last made: `None` before one was recorded.
    pub fn load(&self) -> Option<bool> {
        match std::fs::read_to_string(self.0.as_ref()?).ok()?.trim() {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        }
    }

    /// Records `on`. A failure to record keeps the earlier choice, which a
    /// later change records again.
    pub fn save(&self, on: bool) {
        let Some(path) = &self.0 else {
            return;
        };
        if let Some(folder) = path.parent() {
            let _ = crate::platform::fs::create_private_dir_all(folder);
        }
        let _ = std::fs::write(path, if on { "on\n" } else { "off\n" });
    }

    /// The choice, or, before one was recorded, `present` (whether the
    /// hook's entries are there now), recorded when it is on so a hook
    /// installed before choices were kept is put back once it is lost.
    pub fn or_present(&self, present: impl FnOnce() -> bool) -> bool {
        if let Some(on) = self.load() {
            return on;
        }
        let on = present();
        if on {
            self.save(true);
        }
        on
    }
}

/// A Claude Code hook entry running `command`. With `exec` (Windows), the
/// program and its words go in `command` and `args`, which Claude Code runs
/// without a shell: with no Git Bash it runs a one-line hook in PowerShell,
/// which cannot parse a quoted program followed by arguments, so every
/// Agent Relay hook failed there (customer-success #8/#4). A command
/// [`exec_form`] cannot split exactly keeps the one-line form.
pub fn claude_hook_entry(command: &str, timeout: u64, exec: bool) -> serde_json::Value {
    if exec {
        if let Some((program, args)) = exec_form(command) {
            return serde_json::json!({
                "type": "command", "command": program, "args": args, "timeout": timeout,
            });
        }
    }
    serde_json::json!({"type": "command", "command": command, "timeout": timeout})
}

/// One hook entry's command as the one line [`command`] writes, whichever
/// form the entry is in: an exec-form entry ([`claude_hook_entry`]) reads
/// back as the quoted program, its words, and the socket after `--socket`
/// quoted as [`marker`] quotes it, so an older one-line hook and a newer
/// exec-form one for the same build compare alike.
pub fn command_text(hook: &serde_json::Value) -> Option<String> {
    let command = hook["command"].as_str()?;
    let Some(args) = hook["args"].as_array() else {
        return Some(command.to_string());
    };
    let mut text = crate::relay::outbound::shell_quote(command);
    let mut previous: Option<&str> = None;
    for arg in args {
        let arg = arg.as_str()?;
        text.push(' ');
        if previous == Some("--socket") {
            text.push_str(&quoted(Path::new(arg)));
        } else {
            text.push_str(&crate::relay::outbound::shell_quote(arg));
        }
        previous = Some(arg);
    }
    Some(text)
}

/// A one-line hook command split into its program and words, reading the
/// quoting [`command`] writes on Windows: single-quoted or double-quoted
/// segments, joined when adjacent (`'o'"'"'b'` is `o'b`), and no backslash
/// escapes, since Windows paths are full of backslashes. `None` when a quote
/// is left open or there is no program.
pub fn exec_form(command: &str) -> Option<(String, Vec<String>)> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.trim().chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' => words.extend(word.take()),
            '\'' | '"' => {
                let part = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        close if close == c => break,
                        ch => part.push(ch),
                    }
                }
            }
            _ => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    let mut words = words.into_iter();
    let program = words.next().filter(|program| !program.is_empty())?;
    Some((program, words.collect()))
}

#[cfg(not(windows))]
fn quoted(path: &Path) -> String {
    crate::relay::outbound::shell_quote(&path.to_string_lossy())
}

#[cfg(windows)]
fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUB: &str = "claude-session-hook";

    fn ends(body: &str) -> bool {
        body.ends_with(SUB)
    }

    #[test]
    fn each_build_owns_only_its_own_marker() {
        let a = Path::new(
            "/Users/a/Library/Application Support/com.agentrelay.desktop.a/run/relay.sock",
        );
        let b = Path::new(
            "/Users/a/Library/Application Support/com.agentrelay.desktop.b/run/relay.sock",
        );
        let builds = [
            command("/p", SUB, &Build::Production, a),
            command("/p", SUB, &Build::Development, a),
            command("/p", SUB, &Build::Profile("a".into()), a),
            command("/p", SUB, &Build::Profile("b".into()), b),
        ];
        for (i, ours) in builds.iter().enumerate() {
            for (j, other) in builds.iter().enumerate() {
                assert_eq!(same_build(other, ours, ends), i == j, "{ours} vs {other}");
            }
        }
        // Another executable of the same build is still that build's.
        assert!(same_build(
            &command(
                "/old/Agent Relay Dev Helper",
                SUB,
                &Build::Profile("a".into()),
                a
            ),
            &builds[2],
            ends
        ));
    }

    // Review on #2132: a profile restarted with another socket path (no
    // `XDG_RUNTIME_DIR` this time) still owns the hook it wrote, so refresh
    // replaces it and Off takes it out; another profile's never matches.
    #[test]
    fn a_profile_owns_its_hook_after_its_socket_moves() {
        let acme = Build::Profile("acme".into());
        let before = command(
            "/p",
            SUB,
            &acme,
            Path::new("/run/user/1000/agent-relay-acme/relay.sock"),
        );
        let now = command(
            "/p",
            SUB,
            &acme,
            Path::new("/tmp/agent-relay-acme-1000/relay.sock"),
        );
        assert_ne!(before, now);
        assert_eq!(owner(&before).0, Owner::Profile("acme".into()));
        assert!(same_build(&before, &now, ends));
        let other = command(
            "/p",
            SUB,
            &Build::Profile("other".into()),
            Path::new("/tmp/agent-relay-acme-1000/relay.sock"),
        );
        assert!(!same_build(&other, &now, ends));
        // A hyphen-leading id is kept as one word.
        let hyphen = command("/p", SUB, &Build::Profile("-acme".into()), Path::new("/s"));
        assert_eq!(owner(&hyphen).0, Owner::Profile("-acme".into()));
        assert!(!same_build(&hyphen, &now, ends));
    }

    // A profile hook written before the id marker (`--socket` alone) is
    // still the profile's while it names the socket the profile serves,
    // and is brought up to the marked form; one naming another socket is
    // left to whichever build serves that.
    #[test]
    fn a_socket_only_profile_hook_is_still_recognised() {
        let socket = Path::new("/run/user/1000/agent-relay-acme/relay.sock");
        let legacy = format!("/p {SUB} --socket {}", quoted(socket));
        assert_eq!(owner(&legacy).0, Owner::Socket(quoted(socket).to_string()));
        let ours = command("/p", SUB, &Build::Profile("acme".into()), socket);
        assert!(same_build(&legacy, &ours, ends));
        let elsewhere = command(
            "/p",
            SUB,
            &Build::Profile("acme".into()),
            Path::new("/tmp/agent-relay-acme-1000/relay.sock"),
        );
        assert!(!same_build(&legacy, &elsewhere, ends));
        assert!(!same_build(&legacy, &format!("/p {SUB}"), ends));
    }

    // Review on #2382: an apostrophe in a socket path is now quoted `'"'"'`
    // where earlier releases wrote `'\''`. A legacy hook written that way
    // still names this profile's socket, so it is still the profile's to
    // replace or take out at Off; one naming another socket is not.
    #[cfg(not(windows))]
    #[test]
    fn a_legacy_hook_quoted_the_old_way_is_still_the_profiles() {
        let socket = Path::new("/run/user/1000/o'brien/relay.sock");
        let legacy = format!("/p {SUB} --socket '/run/user/1000/o'\\''brien/relay.sock'");
        let ours = command("/p", SUB, &Build::Profile("acme".into()), socket);
        assert!(
            ours.contains(r#"'/run/user/1000/o'"'"'brien/relay.sock'"#),
            "{ours}"
        );
        assert!(same_build(&legacy, &ours, ends));
        let other = format!("/p {SUB} --socket '/run/user/1000/o'\\''neil/relay.sock'");
        assert!(!same_build(&other, &ours, ends));
        for (word, path) in [
            ("'/a b'", "/a b"),
            ("'/o'\\''b'", "/o'b"),
            (r#"'/o'"'"'b'"#, "/o'b"),
            (r#""/o'b""#, "/o'b"),
            (r"/a\ b", "/a b"),
            (r#""/a\"b\x""#, r#"/a"b\x"#),
        ] {
            assert_eq!(unquoted(word), path, "{word}");
        }
    }

    // Review on #2382: a quoted socket path that itself contains ` --socket `
    // is that hook's whole argument. Split inside it, the tail could match
    // another profile's socket, and refresh would take out a hook that is
    // not that profile's.
    #[cfg(not(windows))]
    #[test]
    fn a_socket_path_containing_the_flag_is_not_split() {
        let tail = Path::new("/tmp/b/agent-relay-acme/relay.sock");
        let legacy =
            format!("/p {SUB} --socket '/tmp/a --socket /tmp/b/agent-relay-acme/relay.sock'");
        assert_eq!(
            owner(&legacy).0,
            Owner::Socket("'/tmp/a --socket /tmp/b/agent-relay-acme/relay.sock'".into())
        );
        let ours = command("/p", SUB, &Build::Profile("acme".into()), tail);
        assert!(!same_build(&legacy, &ours, ends));
        let whole = command(
            "/p",
            SUB,
            &Build::Profile("acme".into()),
            Path::new("/tmp/a --socket /tmp/b/agent-relay-acme/relay.sock"),
        );
        assert!(same_build(&legacy, &whole, ends));
        assert_eq!(owner(&whole).0, Owner::Profile("acme".into()));
    }

    // customer-success #8/#4: on Windows Claude Code runs a one-line hook in
    // PowerShell when it finds no Git Bash, and PowerShell cannot parse a
    // quoted program followed by arguments, so Claude hooks are written in
    // exec form there. Each build's exec-form hook reads back as exactly the
    // one line it replaces, so ownership, refresh and Off see both alike.
    #[test]
    fn exec_form_hooks_read_back_as_the_one_line_they_replace() {
        let program =
            crate::relay::outbound::shell_quote(r"C:\Users\A B\o'b\agent-relay-probe.exe");
        let socket = Path::new(r"C:\Users\A B\run dir\relay.sock");
        for build in [
            Build::Production,
            Build::Development,
            Build::Profile("acme".into()),
        ] {
            let one_line = command(&program, SUB, &build, socket);
            let exec = claude_hook_entry(&one_line, 10, true);
            assert_eq!(exec["command"], r"C:\Users\A B\o'b\agent-relay-probe.exe");
            assert_eq!(exec["args"][0], SUB);
            assert!(exec.get("onFailure").is_none());
            assert_eq!(command_text(&exec).unwrap(), one_line, "{exec}");
            // Both forms are the same build's hook.
            assert!(same_build(&command_text(&exec).unwrap(), &one_line, ends));
        }
        let profile = claude_hook_entry(
            &command(&program, SUB, &Build::Profile("acme".into()), socket),
            10,
            true,
        );
        assert_eq!(
            profile["args"],
            serde_json::json!([
                SUB,
                "--profile=acme",
                "--socket",
                r"C:\Users\A B\run dir\relay.sock"
            ])
        );
        // Without exec the one-line form is kept as it was.
        let one_line = command(&program, SUB, &Build::Production, socket);
        assert_eq!(
            claude_hook_entry(&one_line, 5, false)["command"],
            one_line.as_str()
        );
        assert!(claude_hook_entry(&one_line, 5, false).get("args").is_none());
    }

    #[test]
    fn exec_form_refuses_an_open_quote_or_no_program() {
        for command in ["", "   ", "'C:\\p.exe sub", "\"C:\\p.exe sub", "''"] {
            assert!(exec_form(command).is_none(), "{command:?}");
        }
        assert_eq!(
            exec_form(r#"'C:\o'"'"'b\p.exe' sub --dev"#).unwrap(),
            (
                r"C:\o'b\p.exe".to_string(),
                vec!["sub".to_string(), "--dev".to_string()]
            )
        );
    }

    #[test]
    fn an_unmarked_hook_is_agent_relays_slot() {
        let legacy = format!(
            "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' {SUB}"
        );
        assert_eq!(owner(&legacy).0, Owner::Production);
        assert!(same_build(&legacy, &format!("/p {SUB}"), ends));
        let profile = command(
            "/p",
            SUB,
            &Build::Profile("a".into()),
            Path::new("/s/relay.sock"),
        );
        assert!(!same_build(&legacy, &profile, ends));
    }
}
