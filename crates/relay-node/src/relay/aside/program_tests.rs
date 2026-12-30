//! Delivery by Windows' rules through a real program: a fake `aside.exe`,
//! built here, so that Windows runs these too. The other delivery tests use
//! a shell script (`tests`).
use super::*;
use crate::relay::process::{FakeProcess, FakeProcesses};
use std::time::Instant;

const UID: u32 = 501;
const CHAT: &str = "yowN_0123-abcdeF";
const DAEMON: i32 = 40;
/// What a command line on Windows could mangle: quotes, backslashes before
/// them and at the end, a variable, line breaks and other scripts.
const TEXT: &str =
    "say \"hi\" to C:\\dir\\\\\"x\" %PATH% ^& | $HOME\r\nzweite Zeile: \u{fc} \u{1f44b}\n\\";

/// The tables this module reads, as Aside makes them.
pub(in crate::relay) const SCHEMA: &str = "PRAGMA journal_mode = WAL;
    CREATE TABLE sessions (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT NOT NULL,
      trigger TEXT, status TEXT NOT NULL DEFAULT 'idle', browser_binding TEXT,
      queued_messages TEXT NOT NULL DEFAULT '[]', steering_messages TEXT NOT NULL DEFAULT '[]',
      incognito INTEGER NOT NULL DEFAULT 0, ephemeral INTEGER NOT NULL DEFAULT 0,
      archived_at INTEGER, updated_at INTEGER NOT NULL DEFAULT 1797978840);
    CREATE TABLE session_turns (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT,
      user_message TEXT NOT NULL, final_assistant_message TEXT, started_at INTEGER NOT NULL,
      finished_at INTEGER, aborted_at INTEGER, steering_messages TEXT NOT NULL DEFAULT '[]',
      trailing_messages TEXT NOT NULL DEFAULT '[]');";

/// Writes each run's arguments to a file of its own beside the program.
const PROGRAM: &str = r#"
fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let folder = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let run = (1..).map(|n| folder.join(format!("run-{n}"))).find(|p| !p.exists()).unwrap();
    std::fs::write(run, arguments.join("\0")).unwrap();
}
"#;

struct World {
    home: tempfile::TempDir,
    config: AsideConfig,
    table: FakeProcesses,
    _db: Connection,
}

fn world() -> World {
    let home = tempfile::tempdir().unwrap();
    let mut config = AsideConfig::on(Platform::Windows, &|_| None, home.path());
    config.journal = Some(home.path().join("app/aside/journal"));
    std::fs::create_dir_all(config.state.join("u/0")).unwrap();
    let db = Connection::open(config.state.join("u/0/state.db")).unwrap();
    db.execute_batch(SCHEMA).unwrap();
    db.execute(
        "INSERT INTO sessions (id, title, trigger) \
         VALUES (?1, 'Plan a trip', '{\"type\":\"user\",\"source\":\"new-tab\"}')",
        [CHAT],
    )
    .unwrap();
    let source = home.path().join("aside.rs");
    std::fs::write(&source, PROGRAM).unwrap();
    // Where the installer puts it, found by the ordinary lookup.
    let program = home
        .path()
        .join("AppData/Local/Aside/CLI/current/aside.exe");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    // The compiler beside the cargo that runs this test.
    let rustc = std::env::var_os("CARGO").map_or_else(
        || PathBuf::from("rustc"),
        |cargo| Path::new(&cargo).with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX)),
    );
    let built = Command::new(rustc)
        .args(["--edition", "2021", "-o"])
        .arg(&program)
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    World {
        home,
        config,
        table: FakeProcesses::default(),
        _db: db,
    }
}

impl World {
    fn open_aside(&self) {
        let executable = PathBuf::from("C:/somewhere/daemon.exe");
        self.table
            .trusted_aside
            .lock()
            .unwrap()
            .insert(executable.clone());
        self.table.insert(
            DAEMON,
            FakeProcess {
                uid: UID,
                executable: Some(executable),
                tcp_listeners: vec![(HOST.into(), PORT)],
                ..Default::default()
            },
        );
    }

    fn send(&self) -> InjectOutcome {
        let reference = MessageRef::of("msg-1");
        let text = format!("[via Agent Relay · ref {reference}]\n{TEXT}");
        send(&self.config, &self.table, UID, CHAT, "msg-1", &text)
    }

    /// The arguments of the run numbered `n`.
    fn run(&self, n: usize) -> Option<Vec<String>> {
        let folder = self.home.path().join("AppData/Local/Aside/CLI/current");
        let run = std::fs::read_to_string(folder.join(format!("run-{n}"))).ok()?;
        Some(run.split('\0').map(str::to_string).collect())
    }
}

#[test]
fn a_message_reaches_the_program_unchanged_and_only_once() {
    let world = world();
    world.open_aside();
    let first = world.send();
    assert!(matches!(first, InjectOutcome::Accepted(_)), "{first:?}");
    assert!(matches!(world.send(), InjectOutcome::Accepted(_)));
    let run = world.run(1).unwrap();
    assert_eq!(
        run[..9],
        [
            "session",
            "queue",
            "--host",
            "local",
            "--account",
            "u0",
            "--json",
            "--",
            CHAT
        ]
    );
    assert!(run[9].ends_with(&format!("]\n{TEXT}")), "{:?}", run[9]);
    assert_eq!(run.len(), 10);
    assert_eq!(world.run(2), None);
}

#[test]
fn an_allowed_message_opens_aside_and_is_then_handed_over() {
    let world = world();
    world.config.opener.allow(Arc::new(|id| id == CHAT));
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    let deadline = Instant::now() + Duration::from_secs(30);
    while world.config.opener.opening() {
        assert!(Instant::now() < deadline, "the start never ended");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(world.run(1).unwrap(), ["account", "list", "--json"]);
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert_eq!(world.run(2), None, "one start serves the wait");
    world.open_aside();
    assert!(matches!(world.send(), InjectOutcome::Accepted(_)));
    assert_eq!(world.run(2).unwrap()[1], "queue");
}
