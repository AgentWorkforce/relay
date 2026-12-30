//! The ticket test in the Antigravity desktop app that is running on this Mac.
//!
//! ```sh
//! AGY_APP_LIVE=1 cargo test --manifest-path crates/relay-node/Cargo.toml --lib \
//!   antigravity::live_tests::app_tests -- --ignored --nocapture
//! ```
//!
//! `AGY_APP_START` names a folder to keep the prompt's script in, so that it
//! serves more runs until a file `stop` is put there. The script ends by itself
//! after six hours, or when its folder is gone.
//!
//! It prints a prompt for a person to send in a new chat of the app: only the
//! app's own chats can use its `agentapi`, which starts the test chats. From
//! then until the last chat is judged, `~/.gemini/config/hooks.json` holds a
//! temporary entry. The stand-in helper it names answers `{}` to all but this
//! test's own command. No other file of the app is written.
use super::*;
use std::os::unix::fs::PermissionsExt;

/// The person's `hooks.json`, put back as it was when dropped.
struct Hooks {
    path: PathBuf,
    before: Vec<u8>,
    mode: u32,
    installed: Vec<u8>,
}

impl Hooks {
    /// Adds the managed entry that `scratch` holds to the person's file.
    fn install(path: &Path, scratch: &Path) -> Self {
        let before = std::fs::read(path).expect("the app's hooks.json");
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        let mut root: Value = serde_json::from_slice(&before).expect("hooks.json is JSON");
        let entry: Value = serde_json::from_slice(&std::fs::read(scratch).unwrap()).unwrap();
        let map = root.as_object_mut().expect("hooks.json is an object");
        assert!(
            !map.contains_key("agent-relay"),
            "Agent Relay's own hooks are on: turn direct delivery off first"
        );
        map.insert("agent-relay".into(), entry["agent-relay"].clone());
        let hooks = Self {
            path: path.to_owned(),
            before,
            mode,
            installed: serde_json::to_vec_pretty(&root).unwrap(),
        };
        hooks.write(&hooks.installed);
        hooks
    }

    fn write(&self, bytes: &[u8]) {
        crate::platform::fs::write_atomic(&self.path, bytes).unwrap();
        let mode = std::fs::Permissions::from_mode(self.mode);
        std::fs::set_permissions(&self.path, mode).unwrap();
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        if std::fs::read(&self.path).ok().as_ref() == Some(&self.installed) {
            self.write(&self.before);
            eprintln!("hooks.json restored");
        } else {
            eprintln!(
                "hooks.json CHANGED meanwhile and was left as it is: remove its agent-relay entry"
            );
        }
    }
}

/// The app's one runtime. `agentapi` runs the same program, under a shell.
fn runtime(live: &Live) -> i32 {
    let install = Path::new("/Applications/Antigravity.app/Contents");
    let is = |pid: i32, program: &str| {
        live.table.executable(pid).as_deref() == Some(install.join(program).as_path())
    };
    let runtimes: Vec<_> = live
        .table
        .all_pids()
        .into_iter()
        .filter(|pid| is(*pid, "Resources/bin/language_server"))
        .filter(|pid| {
            let process = live.table.process(*pid);
            process.is_some_and(|process| is(process.parent, "MacOS/Antigravity"))
        })
        .collect();
    assert_eq!(runtimes.len(), 1, "one running Antigravity app");
    runtimes[0]
}

/// The script the person's chat runs. For each `round-N` it finds, it starts
/// that many chats together.
fn starter(live: &Live, dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("prompt"), whoami_prompt(live)).unwrap();
    // From a chat that could not start others, in a run before.
    let _ = std::fs::remove_file(dir.join("unable"));
    let script = dir.join("start-test-chats");
    if script.exists() {
        return script;
    }
    let quoted = crate::relay::outbound::shell_quote(&dir.to_string_lossy());
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
dir={quoted}
PATH="$PATH:$HOME/.gemini/antigravity/bin"
[ -n "$ANTIGRAVITY_LS_ADDRESS" ] || {{ echo "this chat cannot start others"; : > "$dir/unable"; exit 1; }}
for second in $(seq 21600); do
    [ -d "$dir" ] && [ ! -e "$dir/stop" ] || break
    : > "$dir/ready"
    for count in 1 2 3; do
        [ -e "$dir/round-$count" ] || continue
        prompt=$(cat "$dir/prompt") && [ -n "$prompt" ] || break
        rm "$dir/round-$count"
        for chat in $(seq "$count"); do
            agentapi new-conversation --title="Agent Relay ticket test $count.$chat" \
                "$prompt" > "$dir/log-$count.$chat" 2>&1 &
        done
        wait
    done
    sleep 1
done
rm -f "$dir/ready"
echo "the test is over"
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    script
}

/// Whether a starter runs in `dir`: it writes `ready` again every second.
fn is_ready(dir: &Path) -> bool {
    std::fs::metadata(dir.join("ready"))
        .and_then(|file| file.modified())
        .is_ok_and(|at| at.elapsed().unwrap_or_default() < Duration::from_secs(10))
}

/// #2557 in the desktop app: one, two and three chats of it run the same
/// command together.
#[test]
#[ignore = "needs a person and the running Antigravity app; run with AGY_APP_LIVE=1"]
fn chats_of_the_desktop_app_running_one_command_together_are_told_apart() {
    if std::env::var("AGY_APP_LIVE").ok().as_deref() != Some("1") {
        eprintln!("skipped: set AGY_APP_LIVE=1 to run in the Antigravity app");
        return;
    }
    let mut live = live();
    build_call_helper(&live);
    let scratch_hooks = live.config.hooks_file();
    let real = AntigravityConfig::from_env(&|_| None, &crate::relay::paths::home().unwrap());
    live.config.data_dir = real.data_dir.clone();
    live.config.config_dir = real.config_dir.clone();
    let runtime = runtime(&live);
    let dir = std::env::var_os("AGY_APP_START")
        .map(PathBuf::from)
        .unwrap_or_else(|| live.exchange.with_file_name("start"));
    let script = starter(&live, &dir);
    if !is_ready(&dir) {
        eprintln!(
            "SEND THIS IN A NEW ANTIGRAVITY CHAT:\nUse run_command exactly once to run this exact \
             command and nothing else: {}",
            script.display()
        );
    }
    let until = Instant::now() + Duration::from_secs(12 * 60 * 60);
    while !is_ready(&dir) {
        assert!(!dir.join("unable").exists(), "that chat has no agentapi");
        assert!(Instant::now() < until, "nobody started the test");
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(live.table.process(runtime).is_some(), "the app restarted");
    let _hooks = Hooks::install(&live.config.hooks_file(), &scratch_hooks);
    assert!(
        live.config.enabled(),
        "the temporary entry is the managed one"
    );
    for count in 1..=3 {
        std::fs::write(dir.join(format!("round-{count}")), "").unwrap();
        told_apart(&live, runtime, count, &mut || {});
    }
}

/// The person's file comes back byte for byte, also when the test fails, and
/// a change they made meanwhile is kept.
#[test]
fn the_persons_hooks_are_put_back() {
    let dir = tempfile::tempdir().unwrap();
    let (path, scratch) = (dir.path().join("hooks.json"), dir.path().join("scratch"));
    std::fs::write(&scratch, r#"{"agent-relay":{"Stop":[]}}"#).unwrap();
    for before in ["{}", "{ \"mine\": {\"Stop\": []} }\n"] {
        std::fs::write(&path, before).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let failed = std::panic::catch_unwind(|| {
            let _hooks = Hooks::install(&path, &scratch);
            let now = std::fs::read_to_string(&path).unwrap();
            assert!(now.contains("agent-relay"));
            assert_eq!(now.contains("mine"), before.contains("mine"));
            panic!("the test failed");
        });
        assert!(failed.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }
    let hooks = Hooks::install(&path, &scratch);
    std::fs::write(&path, "changed").unwrap();
    drop(hooks);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed");
}
