//! Tickets that tell apart chats running the same command at once.
#![cfg_attr(not(unix), allow(dead_code))]
use super::super::call::{self, may_call_relay};
use super::*;
use crate::relay::process::ProcessInfo;

const COMMAND: &str = "agent-relay-probe whoami --json";
const HOOK: i32 = 200;

/// Two or more chats whose transcripts hold the same command, running now.
struct Chats {
    _home: tempfile::TempDir,
    config: AntigravityConfig,
    table: FakeProcesses,
    helper: PathBuf,
}

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

fn micros(ahead_ms: i64) -> u64 {
    ((now().timestamp_millis() + ahead_ms) * 1_000) as u64
}

fn chats(sids: &[&str]) -> Chats {
    let home = tempfile::tempdir().unwrap();
    let (config, mut table, _) = setup_fake_antigravity(home.path(), sids);
    table.clock = Some(crate::relay::process::StartClock::Micros);
    let helper = home.path().join("agent-relay-probe");
    std::fs::write(&helper, b"bin").unwrap();
    AntigravitySettings::new(&config, helper.clone())
        .set_enabled(true)
        .unwrap();
    table
        .trusted_relay_helpers
        .lock()
        .unwrap()
        .insert(helper.clone());
    let chats = Chats {
        _home: home,
        config,
        table,
        helper,
    };
    for sid in sids {
        chats.records(sid, COMMAND);
    }
    chats
}

impl Chats {
    fn records(&self, sid: &str, command: &str) {
        let at = (now() - chrono::Duration::seconds(1)).to_rfc3339();
        write_rows(
            &self.config,
            sid,
            &[
                json!({"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":at}),
                json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE",
                    "created_at":at,
                    "tool_calls":[{"name":"run_command","args":{"CommandLine":command}}]}),
            ],
        );
    }

    /// The hook's answer for `sid` about to run `command`.
    fn hook(&self, sid: &str, command: &str) -> Option<Value> {
        let launcher = hook_launcher(proof::PLATFORM, &self.config, &self.table, 101, "call");
        self.table.insert(
            HOOK,
            FakeProcess {
                parent: launcher,
                uid: 501,
                start: 40,
                executable: Some(self.helper.clone()),
                arguments: ["agent-relay-probe", "antigravity-hook", "--event", "call"]
                    .map(String::from)
                    .to_vec(),
                cwd: Some(self.config.config_dir.clone()),
                ..Default::default()
            },
        );
        let payload = json!({
            "conversationId": sid,
            "relayEvent": "call",
            "toolCall": {"name": "run_command", "args": {"CommandLine": command}},
        });
        hook_answer(&self.config, &self.table, 501, HOOK, &payload, &|| true)
    }

    /// The command `sid`'s shell is given, with its ticket.
    fn issue(&self, sid: &str) -> String {
        let answer = self.hook(sid, COMMAND).expect("a proven hook");
        let script = answer["overwrite"]["CommandLine"].as_str().unwrap();
        assert!(script.ends_with(&format!("; {COMMAND}")), "{script}");
        script.to_owned()
    }

    /// Antigravity's runtime starts a shell with `script` as process `pid`.
    fn shell(&self, pid: i32, script: &str) -> ProcessInfo {
        self.table.insert(
            pid,
            FakeProcess {
                parent: 101,
                uid: 501,
                start: micros(5),
                executable: Some(PathBuf::from("/bin/zsh")),
                arguments: vec!["zsh".into(), "-c".into(), script.into()],
                has_terminal: true,
                ..Default::default()
            },
        );
        self.table.process(pid).unwrap()
    }

    /// The helper that `script` runs first, under the shell `shell`.
    fn present(&self, shell: i32, script: &str) -> Option<bool> {
        let line = script.split_once("; ").unwrap().0;
        let pid = shell + 1000;
        self.table.insert(
            pid,
            FakeProcess {
                parent: shell,
                uid: 501,
                start: micros(10),
                executable: Some(self.helper.clone()),
                arguments: shell_words::split(line).unwrap(),
                ..Default::default()
            },
        );
        // The shells here are Unix ones whatever system runs the test.
        call::present_on(proof::PLATFORM, &self.config, &self.table, 501, pid, 1)
    }

    /// The shell `pid` replaces itself with its last command.
    fn exec(&self, pid: i32) {
        let mut process = self.table.process_record(pid).unwrap();
        process.executable = Some(PathBuf::from("/usr/local/bin/agent-relay-probe"));
        process.arguments = COMMAND.split(' ').map(String::from).collect();
        self.table.insert(pid, process);
    }

    /// The runtime closes `sid`'s database.
    fn close(&self, sid: &str) {
        let mut runtime = self.table.process_record(101).unwrap();
        let open = runtime.opened_files.as_mut().unwrap();
        open.retain(|file| !file.path.ends_with(format!("{sid}.db")));
        self.table.insert(101, runtime);
    }

    fn name(&self, pid: i32) -> Result<String, caller::Miss> {
        let (host, child) = (self.table.process(101).unwrap(), self.table.process(pid));
        caller::name_on(
            proof::PLATFORM,
            &self.config,
            &self.table,
            501,
            host,
            child,
            &[],
        )
    }
}

const SID_C: &str = "0b9c6a52-31d4-4c3e-9a57-5e0c1d2e3f40";

/// #2557: the same command, at the same moment, in three chats.
#[cfg(unix)]
#[test]
fn identical_commands_started_together_are_each_their_own_chats() {
    let sids = [SID_A, SID_B, SID_C];
    let chats = chats(&sids);
    let scripts = sids.map(|sid| chats.issue(sid));
    for (pid, script) in (300..).zip(&scripts) {
        chats.shell(pid, script);
    }
    // They present in another order than they started.
    for index in [2usize, 0, 1] {
        assert_eq!(
            chats.present(300 + index as i32, &scripts[index]),
            Some(true)
        );
    }
    for (pid, sid) in (300..).zip(sids) {
        assert_eq!(chats.name(pid).as_deref(), Ok(sid), "while it is a shell");
        chats.exec(pid);
        assert_eq!(chats.name(pid).as_deref(), Ok(sid), "once it is replaced");
    }
}

/// Without tickets the same chats cannot be told apart, and still are not.
#[cfg(unix)]
#[test]
fn a_command_without_a_ticket_beside_one_with_it_stays_refused() {
    let chats = chats(&[SID_A, SID_B]);
    let script = chats.issue(SID_A);
    chats.shell(300, &script);
    chats.shell(301, COMMAND);
    assert_eq!(chats.present(300, &script), Some(true));
    chats.exec(300);
    chats.exec(301);
    assert_eq!(chats.name(300).as_deref(), Ok(SID_A));
    assert!(matches!(chats.name(301), Err(caller::Miss::Contested(_))));
}

/// The core reads the ticket from the shell itself when its helper did not
/// reach it, or did before the chat's transcript had the command.
#[cfg(unix)]
#[test]
fn a_shell_that_shows_its_ticket_is_named_without_its_helper() {
    let chats = chats(&[SID_A, SID_B]);
    let script = chats.issue(SID_A);
    chats.shell(300, &script);
    assert_eq!(chats.name(300).as_deref(), Ok(SID_A), "never presented");
    chats.exec(300);
    assert_eq!(chats.name(300).as_deref(), Ok(SID_A));

    let script = chats.issue(SID_A);
    chats.records(SID_A, "sleep 600");
    chats.shell(302, &script);
    assert_eq!(chats.present(302, &script), Some(false), "not recorded yet");
    assert_eq!(chats.name(302), Err(caller::Miss::Unproven));
    chats.exec(302);
    chats.records(SID_A, COMMAND);
    assert_eq!(chats.name(302).as_deref(), Ok(SID_A), "recorded since");
}

/// A core that did not issue the ticket names the command by what the chats
/// recorded, as one without a ticket: another build's, or one that restarted.
#[cfg(unix)]
#[test]
fn a_ticket_of_another_core_is_no_worse_than_none() {
    let chats = chats(&[SID_A, SID_B]);
    let ours = chats.issue(SID_A);
    chats.config.calls.lock().unwrap().forget();
    let id = "0123456789abcdef0123456789abcdef";
    let other = |program: &str, build: &str| {
        format!("{program} antigravity-call --ticket={id}{build}; {COMMAND}")
    };
    let scripts = [
        ours,
        other("/opt/old/agent-relay-probe", ""),
        other("'/Apps/Agent Relay Dev.app/helper'", " --dev"),
        other("agent-relay-probe", " --profile=acme"),
    ];
    for script in scripts {
        chats.shell(300, &script);
        chats.records(SID_B, "sleep 600");
        assert_eq!(chats.name(300).as_deref(), Ok(SID_A), "{script}");
        chats.records(SID_B, COMMAND);
        assert_eq!(chats.name(300), Err(caller::Miss::Unproven), "{script}");
    }
}

/// A chat can write a ticket into its own command, made up or copied from one
/// it ran before. It is that chat's command all the same, and never the one of
/// a chat that runs what follows the ticket.
#[cfg(unix)]
#[test]
fn a_ticket_the_chat_wrote_itself_is_only_text() {
    let chats = chats(&[SID_A, SID_B]);
    let old = chats.issue(SID_B);
    let made_up = format!(
        "{} antigravity-call --ticket={}; {COMMAND}",
        chats.helper.display(),
        "0".repeat(32)
    );
    for written in [made_up, old] {
        chats.records(SID_B, &written);
        // Its hook ran: the command has a ticket of its own.
        let answer = chats.hook(SID_B, &written).unwrap();
        let script = answer["overwrite"]["CommandLine"].as_str().unwrap();
        assert!(script.ends_with(&format!("; {written}")), "{script}");
        chats.shell(300, script);
        assert_eq!(chats.present(300, script), Some(true));
        assert_eq!(chats.name(300).as_deref(), Ok(SID_B));
        // Its hook did not run: A may have run what follows the ticket.
        chats.shell(301, &written);
        assert_eq!(chats.name(301), Err(caller::Miss::Unproven), "{written}");
    }
}

/// A chat that reads a ticket from the real shell cannot take its place while
/// that shell shows it, though the real one's helper never reached the core.
#[cfg(unix)]
#[test]
fn a_copied_ticket_is_nobodys_while_the_real_shell_shows_it() {
    let chats = chats(&[SID_A, SID_B]);
    let script = chats.issue(SID_A);
    chats.shell(300, &script);
    chats.shell(301, &script);
    assert_eq!(chats.present(301, &script), Some(false));
    for pid in [301, 300] {
        assert_eq!(chats.name(pid), Err(caller::Miss::Unproven));
    }
}

/// A shell bound to its own chat does not become another's by showing that
/// chat's ticket.
#[cfg(unix)]
#[test]
fn a_shell_with_a_ticket_cannot_take_another() {
    let chats = chats(&[SID_A, SID_B]);
    let (theirs, own) = (chats.issue(SID_A), chats.issue(SID_B));
    chats.shell(300, &own);
    assert_eq!(chats.present(300, &own), Some(true));
    let mut shell = chats.table.process_record(300).unwrap();
    shell.arguments[2] = theirs.clone();
    chats.table.insert(300, shell);
    assert_eq!(chats.present(300, &theirs), None);
    assert_eq!(chats.name(300).as_deref(), Ok(SID_B));
}

/// One chat cannot use up the tickets of the others.
#[cfg(unix)]
#[test]
fn a_chat_that_leaves_tickets_unused_loses_only_its_own() {
    let chats = chats(&[SID_A, SID_B]);
    let theirs = chats.issue(SID_A);
    for _ in 0..40 {
        chats.issue(SID_B);
    }
    let last = chats.issue(SID_B);
    for (pid, script, sid) in [(300, theirs, SID_A), (301, last, SID_B)] {
        chats.shell(pid, &script);
        assert_eq!(chats.present(pid, &script), Some(true));
        assert_eq!(chats.name(pid).as_deref(), Ok(sid));
    }
}

/// A `hooks.json` entry from before the call hook still delivers messages.
#[cfg(unix)]
#[test]
fn an_entry_without_the_call_hook_stays_enabled() {
    let chats = chats(&[SID_A]);
    let file = chats.config.hooks_file();
    let mut root: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let groups = root["agent-relay"]["PreToolUse"].as_array_mut().unwrap();
    assert_eq!(groups.len(), 2);
    groups.pop();
    std::fs::write(&file, root.to_string()).unwrap();
    assert!(chats.config.enabled());
    root["agent-relay"]["PreToolUse"] = json!([]);
    std::fs::write(&file, root.to_string()).unwrap();
    assert!(!chats.config.enabled());
}

/// Another chat that copies a ticket is refused, and so is the first from
/// then on: nothing says which of the two shells is Antigravity's own.
#[cfg(unix)]
#[test]
fn a_ticket_presented_from_two_shells_is_nobodys() {
    // The copy comes after the real shell has replaced itself, or before that
    // starts. In the second case it is served until then.
    for replaced in [true, false] {
        let chats = chats(&[SID_A, SID_B]);
        let script = chats.issue(SID_A);
        chats.shell(300, &script);
        assert_eq!(chats.present(300, &script), Some(true));
        assert_eq!(chats.present(300, &script), Some(true), "the same shell");
        assert_eq!(chats.name(300).as_deref(), Ok(SID_A));
        if replaced {
            chats.exec(300);
        }
        chats.shell(301, &script);
        assert_eq!(chats.present(301, &script), Some(false));
        for pid in [300, 301] {
            assert_eq!(chats.name(pid), Err(caller::Miss::Unproven));
            chats.exec(pid);
            assert_eq!(chats.name(pid), Err(caller::Miss::Unproven));
        }
    }
}

#[cfg(unix)]
#[test]
fn only_the_shell_the_ticket_was_issued_for_can_present_it() {
    type Change = fn(&Chats, &str);
    let refused: [(&str, Change); 7] = [
        ("another command", |chats, script| {
            let ticket = script.split_once("; ").unwrap().0;
            chats.shell(300, &format!("{ticket}; agent-relay-probe send --to x"));
        }),
        ("no terminal", |chats, _| {
            let mut shell = chats.table.process_record(300).unwrap();
            shell.has_terminal = false;
            chats.table.insert(300, shell);
        }),
        ("not the runtime's child", |chats, _| {
            chats.shell(299, "zsh");
            let mut shell = chats.table.process_record(300).unwrap();
            shell.parent = 299;
            chats.table.insert(300, shell);
        }),
        ("started before the ticket", |chats, _| {
            let mut shell = chats.table.process_record(300).unwrap();
            shell.start = micros(-60_000);
            chats.table.insert(300, shell);
        }),
        ("another user's shell", |chats, _| {
            let mut shell = chats.table.process_record(300).unwrap();
            shell.uid = 502;
            chats.table.insert(300, shell);
        }),
        ("a command the chat did not record", |chats, _| {
            chats.records(SID_A, "sleep 600");
        }),
        ("another runtime", |chats, _| {
            let mut runtime = chats.table.process_record(101).unwrap();
            runtime.start += 1;
            chats.table.insert(101, runtime);
        }),
    ];
    for (why, change) in refused {
        let chats = chats(&[SID_A, SID_B]);
        let script = chats.issue(SID_A);
        chats.shell(300, &script);
        change(&chats, &script);
        assert_ne!(chats.present(300, &script), Some(true), "{why}");
        assert!(chats.name(300).is_err(), "{why}");
    }
}

/// A shell that ends gives its pid, never its chat, to the next process.
#[cfg(unix)]
#[test]
fn a_reused_pid_is_not_the_shell_that_presented() {
    let chats = chats(&[SID_A, SID_B]);
    let script = chats.issue(SID_A);
    chats.shell(300, &script);
    assert_eq!(chats.present(300, &script), Some(true));
    let mut next = chats.table.process_record(300).unwrap();
    next.start += 1;
    chats.table.insert(300, next);
    chats.exec(300);
    assert!(matches!(chats.name(300), Err(caller::Miss::Contested(_))));
}

/// Closing the copying chat does not settle whose a copied ticket is.
#[cfg(unix)]
#[test]
fn a_copied_ticket_stays_nobodys_when_one_chat_is_left() {
    let chats = chats(&[SID_A, SID_B]);
    let script = chats.issue(SID_A);
    chats.shell(300, &script);
    chats.shell(301, &script);
    assert_eq!(chats.present(300, &script), Some(false));
    chats.close(SID_B);
    let (host, held) = (chats.table.process(101).unwrap(), [SID_A.to_owned()]);
    for pid in [300, 301] {
        let child = chats.table.process(pid);
        // The rule for one chat on `agy` and Windows would name it.
        let host = (host, Host::Cli);
        let chat = call::chat_of(
            proof::PLATFORM,
            &chats.config,
            &chats.table,
            host,
            child,
            &held,
        );
        assert_eq!(chat, Some(None));
        assert_eq!(chats.name(pid), Err(caller::Miss::Unproven));
    }
}

/// A ticket never costs the only chat its name.
#[cfg(unix)]
#[test]
fn the_only_chat_is_named_when_its_ticket_proves_nothing() {
    let chats = chats(&[SID_A]);
    let script = chats.issue(SID_A);
    chats.shell(300, &script);
    let mut shell = chats.table.process_record(300).unwrap();
    shell.has_terminal = false;
    chats.table.insert(300, shell);
    assert_eq!(chats.present(300, &script), None);
    assert_eq!(chats.name(300).as_deref(), Ok(SID_A));
}

/// A chat that Antigravity closed is not named by its old ticket.
#[cfg(unix)]
#[test]
fn a_ticket_names_only_a_chat_the_runtime_still_holds() {
    let chats = chats(&[SID_A, SID_B]);
    let script = chats.issue(SID_A);
    chats.shell(300, &script);
    assert_eq!(chats.present(300, &script), Some(true));
    chats.close(SID_A);
    assert_eq!(chats.name(300), Err(caller::Miss::Unproven));
}

#[test]
fn only_a_command_that_may_call_agent_relay_is_changed() {
    for command in [
        "agent-relay-probe whoami",
        "/Users/me/.agentworkforce/desktop/bin/agent-relay-probe-app send",
        "AGENT-RELAY-PROBE.EXE whoami",
        "curl --unix-socket ~/com.agentrelay.desktop/run/relay.sock http://x/whoami",
        r"& 'C:\Program Files\Agent Relay\agent-relay-probe.exe' whoami",
        "x=$(agent-relay-probe whoami)",
        "'/Applications/Agent Relay.app/Contents/Helpers/Agent Relay Helper' whoami",
    ] {
        assert!(may_call_relay(command), "{command}");
    }
    for command in [
        "ls -la",
        "npm test",
        "",
        "ls /Users/agentrelay/Projects",
        "git clone https://github.com/agent-relay/x.git",
    ] {
        assert!(!may_call_relay(command), "{command}");
    }
    assert!(!may_call_relay(&format!(
        "agent-relay {}",
        "x".repeat(65 * 1024)
    )));
    if !proof::SUPPORTED {
        return;
    }
    let chats = chats(&[SID_A, SID_B]);
    assert_eq!(chats.hook(SID_A, "npm test"), Some(json!({})));
    // A conversation this runtime does not hold gets none.
    assert_eq!(chats.hook(SID_C, COMMAND), None);
}

#[test]
fn windows_commands_are_given_a_powershell_line() {
    let home = tempfile::tempdir().unwrap();
    let config = AntigravityConfig::from_env(&|_| None, home.path());
    config.set_helper(PathBuf::from(
        r"C:\Program Files\Agent Relay\it's O’Brien.exe",
    ));
    let runtime = ProcessInfo {
        pid: 101,
        parent: 100,
        uid: 501,
        start: 20,
    };
    let payload = json!({"toolCall": {"name": "run_command", "args": {"CommandLine": COMMAND}}});
    let issue = |host| {
        call::issue(
            proof::Platform::Windows,
            &config,
            &FakeProcesses::default(),
            runtime,
            host,
            SID_A,
            &payload,
        )
    };
    let answer = issue(Host::Desktop);
    let script = answer["overwrite"]["CommandLine"].as_str().unwrap();
    assert!(
        script.starts_with(
            r"& 'C:\Program Files\Agent Relay\it''s O’’Brien.exe' antigravity-call --ticket="
        ),
        "{script}"
    );
    assert!(script.ends_with(&format!("; {COMMAND}")), "{script}");
    // How the CLI starts its shells there is not known.
    assert_eq!(issue(Host::Cli), json!({}));
}

/// The ticket goes through the program the command itself names, so that a
/// person's permission rule for that program covers both.
#[cfg(unix)]
#[test]
fn a_ticket_is_presented_by_the_name_the_command_uses() {
    let chats = chats(&[SID_A, SID_B]);
    let home = &chats.config.home;
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&chats.helper, bin.join("agent-relay-probe-app")).unwrap();
    std::fs::write(bin.join("agent-relay-other"), b"another program").unwrap();
    let link = bin.join("agent-relay-probe-app").display().to_string();
    let helper = chats.helper.display().to_string();
    for (command, program) in [
        (format!("cd /tmp && {link} whoami"), link.as_str()),
        (
            "~/.local/bin/agent-relay-probe-app whoami".into(),
            "~/.local/bin/agent-relay-probe-app",
        ),
        (
            "agent-relay-probe-app whoami".into(),
            "agent-relay-probe-app",
        ),
        // Not the helper, or not to be found.
        ("agent-relay-other whoami".into(), helper.as_str()),
        ("agent-relay-probe whoami".into(), helper.as_str()),
        ("./agent-relay-probe-app whoami".into(), helper.as_str()),
        ("echo 'unclosed agent-relay".into(), helper.as_str()),
    ] {
        let answer = chats.hook(SID_A, &command).unwrap();
        let script = answer["overwrite"]["CommandLine"].as_str().unwrap();
        let start = format!("{program} antigravity-call --ticket=");
        assert!(script.starts_with(&start), "{command}: {script}");
        assert!(script.ends_with(&format!("; {command}")), "{script}");
    }
}

/// Two chats' PowerShells that show the same command are told apart by their
/// tickets, by the rules for Windows whatever system runs the test.
#[test]
fn windows_shells_are_named_by_the_ticket_they_show() {
    let windows = proof::Platform::Windows;
    let home = tempfile::tempdir().unwrap();
    let (config, mut table, _) = setup_fake_antigravity(home.path(), &[SID_A, SID_B]);
    table.clock = Some(crate::relay::process::StartClock::Micros);
    let chats = Chats {
        helper: PathBuf::from(r"C:\Program Files\Agent Relay\agent-relay-probe.exe"),
        _home: home,
        config,
        table,
    };
    chats.config.set_helper(chats.helper.clone());
    let runtime = chats.table.process(101).unwrap();
    let held = [SID_A.to_owned(), SID_B.to_owned()];
    let powershell = |pid: i32, executable: PathBuf, script: &str| {
        let shown = format!(
            "try {{ $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
             [Console]::OutputEncoding = $OutputEncoding }} catch {{}}; {script}"
        );
        chats.table.insert(
            pid,
            FakeProcess {
                parent: 101,
                uid: 501,
                start: micros(5),
                executable: Some(executable),
                arguments: vec!["powershell".into(), "-Command".into(), shown],
                ..Default::default()
            },
        );
    };
    let name = |pid: i32| {
        let child = chats.table.process(pid);
        let host = (runtime, Host::Desktop);
        call::chat_of(windows, &chats.config, &chats.table, host, child, &held)
    };
    let system = proof::windows_powershell().unwrap();
    let payload = json!({"toolCall": {"name": "run_command", "args": {"CommandLine": COMMAND}}});
    let scripts = [SID_A, SID_B].map(|sid| {
        chats.records(sid, COMMAND);
        let (config, table) = (&chats.config, &chats.table);
        let answer = call::issue(
            windows,
            config,
            table,
            runtime,
            Host::Desktop,
            sid,
            &payload,
        );
        answer["overwrite"]["CommandLine"]
            .as_str()
            .unwrap()
            .to_owned()
    });
    powershell(301, system.clone(), &scripts[1]);
    powershell(300, system.clone(), &scripts[0]);
    assert_eq!(name(300), Some(Some(SID_A.to_owned())));
    assert_eq!(name(301), Some(Some(SID_B.to_owned())));
    // Another program that shows the ticket is no shell of `run_command`.
    powershell(302, r"C:\Users\me\powershell.exe".into(), &scripts[0]);
    assert_eq!(name(302), None);
    // A second PowerShell that shows it makes it nobody's.
    powershell(303, system, &scripts[0]);
    assert_eq!(name(303), Some(None));
    assert_eq!(name(300), Some(None));
}
