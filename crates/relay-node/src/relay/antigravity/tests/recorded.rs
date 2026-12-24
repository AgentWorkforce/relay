//! Naming a tool process's chat by when Antigravity recorded each command.
use super::*;
use crate::relay::process::StartClock;

const COMMAND: &str = "agent-relay-probe whoami --json";

/// A step's `metadata` and `task_details`.
type Record = (Vec<u8>, Vec<u8>);

fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
    bytes
}

fn number(field: u64, value: u64) -> Vec<u8> {
    [varint(field << 3), varint(value)].concat()
}

fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
    [&varint(field << 3 | 2), &varint(value.len() as u64), value].concat()
}

fn time(field: u64, second: u32) -> Vec<u8> {
    time_ms(field, u64::from(second) * 1_000 + 163)
}

/// `ms` after the day began, and a little.
fn time_ms(field: u64, ms: u64) -> Vec<u8> {
    let day = chrono::DateTime::parse_from_rfc3339(&super::at(0)).unwrap();
    let nanos = ms % 1_000 * 1_000_000 + 129_000;
    let at = [
        number(1, day.timestamp() as u64 + ms / 1_000),
        number(2, nanos),
    ]
    .concat();
    bytes(field, &at)
}

/// A step's record: its command and when it was pending, ran and, if it did,
/// moved to the background. The other fields are ones Antigravity writes.
fn step(command: &str, running: &[u32], background: Option<u32>) -> Record {
    let ms = |second: &u32| u64::from(*second) * 1_000 + 163;
    let running: Vec<u64> = running.iter().map(ms).collect();
    step_ms(command, &running, background.as_ref().map(ms))
}

/// `step`, with its times in milliseconds.
fn step_ms(command: &str, running: &[u64], background: Option<u64>) -> Record {
    let arguments = json!({"CommandLine":command,"WaitMsBeforeAsync":5000}).to_string();
    let call = [
        bytes(1, b"call_1"),
        bytes(2, b"run_command"),
        bytes(3, arguments.as_bytes()),
    ];
    let state = |state: u64, at: u64| bytes(1, &[number(1, state), time_ms(2, at)].concat());
    let changes: Vec<u8> = running
        .iter()
        .flat_map(|at| [state(1, *at), state(2, *at)].concat())
        .collect();
    let metadata = [
        time(1, 50),
        number(3, 2),
        bytes(4, &call.concat()),
        bytes(26, &changes),
        number(38, 1),
    ];
    let task = background.map(|at| [bytes(4, command.as_bytes()), time_ms(8, at)].concat());
    (metadata.concat(), task.unwrap_or_default())
}

fn record(config: &AntigravityConfig, sid: &str, steps: &[(i64, Record)]) {
    // The file stays the one the runtime holds open.
    let db = Connection::open(config.conversations().join(format!("{sid}.db"))).unwrap();
    db.execute_batch(
        "DROP TABLE IF EXISTS steps;
         CREATE TABLE steps (idx integer PRIMARY KEY, metadata blob, task_details blob);",
    )
    .unwrap();
    for (idx, (metadata, task)) in steps {
        db.execute(
            "INSERT INTO steps VALUES (?1, ?2, ?3)",
            rusqlite::params![idx, metadata, task],
        )
        .unwrap();
    }
}

/// Chat A's Relay command is process 102, started at 100, beside `rows` of
/// chat B.
fn beside(home: &Path, rows: &[Value]) -> (AntigravityConfig, FakeProcesses) {
    let (config, table) = runtime_running(home, &[SID_A, SID_B], WHOAMI);
    for sid in [SID_A, SID_B] {
        std::fs::write(config.conversations().join(format!("{sid}.db")), b"").unwrap();
    }
    write_rows(&config, SID_A, &[prompt(90), response(1, 95, &[COMMAND])]);
    write_rows(&config, SID_B, rows);
    (config, table)
}

#[test]
fn a_siblings_command_blocks_only_while_it_can_have_started() {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(50), response(1, 60, &["sleep 600"])];
    let (config, table) = beside(home.path(), &rows);
    assert_eq!(named(&config, &table), None, "no record");
    for (running, background, name) in [
        (&[61][..], None, None),
        (&[61], Some(66), Some(SID_A)),
        // It waited its turn, or for the person, before it started.
        (&[61], Some(97), Some(SID_A)),
        (&[61], Some(99), Some(SID_A)),
        (&[61], Some(101), None),
        (&[61], Some(110), None),
        (&[61, 97], None, None),
        (&[61, 97], Some(66), None),
        (&[61, 63], Some(68), Some(SID_A)),
        (&[103], None, Some(SID_A)),
        (&[101], None, Some(SID_A)),
        (&[100], None, None),
        (&[], None, None),
    ] {
        record(
            &config,
            SID_B,
            &[(2, step("sleep 600", running, background))],
        );
        assert_eq!(
            named(&config, &table).as_deref(),
            name,
            "{running:?} {background:?}"
        );
    }
}

/// What is said of A's command, which started at 100.400, by a system whose
/// processes `clock` times, while B's record of the same command is `times`.
/// Contested between both chats.
fn both() -> caller::Miss {
    let mut chats = vec![SID_A.to_owned(), SID_B.to_owned()];
    chats.sort();
    caller::Miss::Contested(chats)
}

fn beside_the_same(clock: StartClock, times: (u64, Option<u64>)) -> Result<String, caller::Miss> {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(94), response(1, 95, &[COMMAND])];
    let (config, mut table) = beside(home.path(), &rows);
    table.clock = Some(clock);
    record(&config, SID_A, &[(2, step_ms(COMMAND, &[100_380], None))]);
    record(
        &config,
        SID_B,
        &[(2, step_ms(COMMAND, &[times.0], times.1))],
    );
    let host = table.process(101).unwrap();
    let child = table.process(102);
    caller::name_on(
        proof::Platform::MacOs,
        &config,
        &table,
        501,
        host,
        child,
        &[],
    )
}

#[test]
fn chats_that_start_the_same_command_moments_apart_are_told_apart_on_macos() {
    let a = || Ok(SID_A.to_owned());
    let contested = || Err(both());
    for (running, background, on_macos) in [
        // The two starts measured in the refusal this is for were 224 ms apart.
        (100_604, None, a()),
        (100_501, None, a()),
        // Too close to tell, or B's was there first.
        (100_490, None, contested()),
        (100_400, None, contested()),
        (100_200, None, contested()),
        // It had moved to the background before A's started.
        (95_000, Some(100_200), a()),
        (95_000, Some(100_350), contested()),
    ] {
        let times = (running, background);
        assert_eq!(
            beside_the_same(StartClock::Micros, times),
            on_macos,
            "{times:?}"
        );
        assert_eq!(
            beside_the_same(StartClock::Windows, times),
            contested(),
            "{times:?}"
        );
    }
    assert_eq!(beside_the_same(StartClock::Windows, (102_500, None)), a());
}

#[test]
fn a_contested_command_is_named_once_the_other_ends() {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(94), response(1, 95, &[COMMAND])];
    let (config, table) = beside(home.path(), &rows);
    record(&config, SID_B, &[(2, step_ms(COMMAND, &[100_200], None))]);
    let name = || {
        let (host, child) = (table.process(101).unwrap(), table.process(102));
        caller::name_on(
            proof::Platform::MacOs,
            &config,
            &table,
            501,
            host,
            child,
            &[],
        )
    };
    assert_eq!(name(), Err(both()));
    let ended = result(2, 101, "DONE", "Command exited with code 0.");
    write_rows(
        &config,
        SID_B,
        &[prompt(94), response(1, 95, &[COMMAND]), ended],
    );
    assert_eq!(name().as_deref(), Ok(SID_A));
    // Waiting gives no chat a command that it did not record.
    let other = [prompt(94), response(1, 95, &["sleep 600"])];
    write_rows(&config, SID_A, &other);
    write_rows(&config, SID_B, &other);
    assert_eq!(name(), Err(caller::Miss::Unproven));
    // One that cannot be read is not something to wait for.
    std::fs::write(transcript_path(&config, SID_B), b"{\n").unwrap();
    assert_eq!(name(), Err(caller::Miss::Unproven));
}

/// Closes `sid`, last written well before the command under test started.
fn close(config: &AntigravityConfig, table: &FakeProcesses, sid: &str) {
    let written = chrono::DateTime::parse_from_rfc3339(&at(95)).unwrap();
    let path = transcript_path(config, sid);
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(written.into()).unwrap();
    let mut runtime = table.process_record(101).unwrap();
    let open = runtime.opened_files.as_mut().unwrap();
    open.retain(|file| !file.path.ends_with(format!("{sid}.db")));
    table.insert(101, runtime);
}

/// The caller's own chat may be closed while its command runs. A look that
/// follows a contested one still counts it, so it never names the other chat.
#[test]
fn a_chat_closed_since_a_contested_look_still_counts() {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(94), response(1, 95, &[COMMAND])];
    let (config, table) = beside(home.path(), &rows);
    write_rows(&config, SID_A, &rows);
    let look = |contested: &[String]| {
        let (host, child) = (table.process(101).unwrap(), table.process(102));
        let platform = proof::Platform::MacOs;
        caller::name_on(platform, &config, &table, 501, host, child, contested)
    };
    let Err(caller::Miss::Contested(chats)) = look(&[]) else {
        panic!("not contested");
    };

    close(&config, &table, SID_A);
    let path = transcript_path(&config, SID_A);
    assert_eq!(look(&[]).as_deref(), Ok(SID_B), "a first look misses it");
    assert_eq!(look(&chats), Err(both()));

    // Its own transcript can still rule it out, and only if it can be read.
    let ended = result(2, 96, "DONE", "Command exited with code 0.");
    write_rows(&config, SID_A, &[rows[0].clone(), rows[1].clone(), ended]);
    assert_eq!(look(&chats).as_deref(), Ok(SID_B));
    std::fs::remove_file(&path).unwrap();
    assert_eq!(look(&chats), Err(caller::Miss::Unproven));
}

/// A contested chat that is deleted is not forgotten by a look that is still
/// contested between others.
#[test]
fn a_chat_deleted_while_others_are_contested_is_not_forgotten() {
    const SID_C: &str = "0b9c6a52-31d4-4c3e-9a57-5e0c1d2e3f40";
    let home = tempfile::tempdir().unwrap();
    let (config, table) = runtime_running(home.path(), &[SID_A, SID_B, SID_C], WHOAMI);
    let rows = [prompt(94), response(1, 95, &[COMMAND])];
    let ended = result(2, 96, "DONE", "Command exited with code 0.");
    let ended = [rows[0].clone(), rows[1].clone(), ended];
    for sid in [SID_A, SID_B, SID_C] {
        std::fs::write(config.conversations().join(format!("{sid}.db")), b"").unwrap();
        write_rows(&config, sid, &rows);
    }
    let look = |contested: &[String]| {
        let (host, child) = (table.process(101).unwrap(), table.process(102));
        let platform = proof::Platform::MacOs;
        caller::name_on(platform, &config, &table, 501, host, child, contested)
    };
    let chats = |miss| match miss {
        Err(caller::Miss::Contested(chats)) => chats,
        other => panic!("{other:?}"),
    };
    let first = chats(look(&[]));
    assert_eq!(first.len(), 3);
    // One that is ruled out is still looked at again.
    write_rows(&config, SID_C, &ended);
    let second = chats(look(&first));
    assert_eq!(second, first);

    std::fs::remove_file(transcript_path(&config, SID_A)).unwrap();
    assert_eq!(look(&second), Err(caller::Miss::Unproven));
    write_rows(&config, SID_C, &rows);
    assert_eq!(look(&second), Err(caller::Miss::Unproven));
}

/// The same through the directory the daemon asks.
#[cfg(not(windows))]
#[test]
fn a_contested_caller_is_looked_up_again_by_what_the_first_look_proved() {
    use crate::relay::local::{LocalConfig, LocalSessions};
    use crate::relay::sessions::{CallerMiss, SessionDirectory};
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(94), response(1, 95, &[COMMAND])];
    let (config, table) = beside(home.path(), &rows);
    write_rows(&config, SID_A, &rows);
    // The caller is a program that the command started.
    let mut caller = table.process_record(102).unwrap();
    caller.parent = 102;
    caller.start += 1;
    table.insert(103, caller.clone());
    let table = std::sync::Arc::new(table);
    let mut local = LocalConfig::from_env(&|_| None, home.path());
    local.uid = 501;
    let sessions = LocalSessions::new(local, table.clone());
    let Err(CallerMiss::Contested(contest)) = sessions.caller(103) else {
        panic!("not contested");
    };
    close(&config, &table, SID_A);
    assert_eq!(
        sessions.caller_again(&contest),
        Err(CallerMiss::Contested(contest.clone()))
    );

    let ended = result(2, 96, "DONE", "Command exited with code 0.");
    write_rows(&config, SID_A, &[rows[0].clone(), rows[1].clone(), ended]);
    let named = sessions.caller_again(&contest).unwrap();
    assert_eq!(named.target.id, SID_B);

    // A command can become a shell that shows another chat's script.
    let command = table.process_record(102).unwrap();
    let mut shell = command.clone();
    shell.executable = Some("/bin/zsh".into());
    shell.arguments = ["/bin/zsh", "-c", COMMAND].map(str::to_owned).to_vec();
    table.insert(102, shell);
    assert_eq!(sessions.caller(103).unwrap().target.id, SID_B);
    assert_eq!(
        sessions.caller_again(&contest),
        Err(CallerMiss::Unattributed)
    );
    table.insert(102, command);

    // Its pid now belongs to another process.
    caller.start += 1;
    table.insert(103, caller);
    assert_eq!(
        sessions.caller_again(&contest),
        Err(CallerMiss::Unattributed)
    );
}

/// A pid reused after the first ancestry read, while the look scans chats, cannot
/// become the identity saved for the contested socket peer.
#[cfg(not(windows))]
#[test]
fn a_contested_first_look_keeps_the_caller_seen_before_scanning() {
    use crate::relay::local::{LocalConfig, LocalSessions};
    use crate::relay::sessions::{CallerMiss, SessionDirectory};
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(94), response(1, 95, &[COMMAND])];
    let (config, table) = beside(home.path(), &rows);
    write_rows(&config, SID_A, &rows);
    let mut caller = table.process_record(102).unwrap();
    caller.parent = 102;
    caller.start += 1;
    table.insert(103, caller.clone());
    let table = std::sync::Arc::new(table);
    let mut local = LocalConfig::from_env(&|_| None, home.path());
    local.uid = 501;
    let sessions = LocalSessions::new(local, table.clone());

    let Err(CallerMiss::Contested(unchanged)) = sessions.caller(103) else {
        panic!("unchanged caller was not contested");
    };
    let ended = result(2, 96, "DONE", "Command exited with code 0.");
    write_rows(
        &config,
        SID_A,
        &[rows[0].clone(), rows[1].clone(), ended.clone()],
    );
    assert_eq!(sessions.caller_again(&unchanged).unwrap().target.id, SID_B);

    write_rows(&config, SID_A, &rows);
    let original = table.process(103).unwrap();
    caller.start += 1;
    table
        .replace_after_first_caller_read
        .lock()
        .unwrap()
        .replace((103, caller));
    let Err(CallerMiss::Contested(reused)) = sessions.caller(103) else {
        panic!("reused caller was not contested");
    };
    assert_eq!(reused.caller, original);
    write_rows(&config, SID_A, &[rows[0].clone(), rows[1].clone(), ended]);
    assert_eq!(
        sessions.caller_again(&reused),
        Err(CallerMiss::Unattributed)
    );
}

/// Verifying the app's seal takes a third of a second on macOS, and a caller
/// blocks other chats' commands until it has its name.
#[cfg(not(windows))]
#[test]
fn a_lookup_verifies_the_app_once_and_the_next_one_again() {
    use crate::relay::local::{LocalConfig, LocalSessions};
    use crate::relay::sessions::{CallerMiss, SessionDirectory};
    use std::sync::atomic::Ordering;
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(94), response(1, 95, &[COMMAND])];
    let (config, table) = beside(home.path(), &rows);
    let table = std::sync::Arc::new(table);
    let mut local = LocalConfig::from_env(&|_| None, home.path());
    local.uid = 501;
    let sessions = LocalSessions::new(local, table.clone());
    let checks = || table.antigravity_bundle_checks.swap(0, Ordering::SeqCst);
    checks();

    let Err(CallerMiss::Contested(contest)) = sessions.caller(102) else {
        panic!("not contested");
    };
    assert_eq!(checks(), 1, "a contested look");
    let ended = result(2, 101, "DONE", "Command exited with code 0.");
    write_rows(&config, SID_B, &[rows[0].clone(), rows[1].clone(), ended]);
    assert_eq!(
        sessions.caller_again(&contest).unwrap().target.id,
        SID_A,
        "looked up again"
    );
    assert_eq!(checks(), 1, "a later look");
    assert_eq!(sessions.caller(102).unwrap().target.id, SID_A);
    assert_eq!(checks(), 1, "a first look that names the chat");

    // An app changed since is not trusted for having been so before.
    let bundles = std::mem::take(&mut *table.trusted_antigravity_bundles.lock().unwrap());
    assert!(sessions.caller(102).is_err());
    assert_eq!(
        sessions.caller_again(&contest),
        Err(CallerMiss::Unattributed)
    );
    assert!(checks() >= 2, "one that fails is never remembered");
    *table.trusted_antigravity_bundles.lock().unwrap() = bundles;
    assert_eq!(sessions.caller(102).unwrap().target.id, SID_A);

    // Outside a lookup every question is asked, after one that panicked too.
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        proof::lookup(&*table, || panic!("in a lookup"))
    }));
    assert!(panicked.is_err());
    checks();
    for _ in 0..2 {
        assert!(proof::is_antigravity_process(&*table, 101, 501));
    }
    assert_eq!(checks(), 2);
}

/// What one table proves in a lookup says nothing about another's.
#[cfg(not(windows))]
#[test]
fn a_lookup_keeps_only_what_its_own_table_proved() {
    use crate::relay::process::ProcessSnapshot;
    use std::sync::{atomic::Ordering, Arc};
    let homes = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let [trusting, other] = homes
        .each_ref()
        .map(|home| Arc::new(beside(home.path(), &[prompt(94)]).1));
    let is_antigravity = |table: &dyn ProcessTable| proof::is_antigravity_process(table, 101, 501);
    let checks = |table: &FakeProcesses| table.antigravity_bundle_checks.swap(0, Ordering::SeqCst);
    checks(&trusting);
    checks(&other);
    proof::lookup(&*trusting, || {
        assert!(is_antigravity(&*trusting));
        // The same app at the same path, which the other table still trusts,
        // then no longer does.
        assert!(is_antigravity(&*other));
        proof::lookup(&*other, || assert!(is_antigravity(&*other)));
        assert_eq!(checks(&other), 2, "asked each time");
        other.trusted_antigravity_bundles.lock().unwrap().clear();
        assert!(!is_antigravity(&*other));
        proof::lookup(&*other, || assert!(!is_antigravity(&*other)));
        // The first table's own lookup goes on.
        assert!(is_antigravity(&*trusting));
    });
    assert_eq!(checks(&trusting), 1);

    // A snapshot and the table it reads count as one.
    let snapshot = ProcessSnapshot::new(trusting.clone());
    proof::lookup(&snapshot, || {
        assert!(is_antigravity(&snapshot) && is_antigravity(&*trusting));
    });
    assert_eq!(checks(&trusting), 1);
}

#[test]
fn a_record_that_is_not_understood_rules_nothing_out() {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(50), response(1, 60, &["sleep 600"])];
    let (config, table) = beside(home.path(), &rows);
    let good = step("sleep 600", &[61], Some(66));
    record(&config, SID_B, &[(2, good.clone())]);
    assert_eq!(named(&config, &table).as_deref(), Some(SID_A));

    let (metadata, task) = good;
    let cut = |bytes: &[u8]| bytes[..bytes.len() - 1].to_vec();
    let at = chrono::DateTime::parse_from_rfc3339(&super::at(66)).unwrap();
    let seconds = number(1, at.timestamp() as u64);
    let long_second = bytes(8, &[seconds.clone(), number(2, 1_000_000_000)].concat());
    let mut too_large = varint(2 << 3);
    too_large.extend([[0x80; 9].as_slice(), &[2]].concat());
    let too_large = bytes(8, &[seconds, too_large].concat());
    for (what, idx, metadata, task) in [
        ("another step", 3, metadata.clone(), task.clone()),
        (
            "another command",
            2,
            step("make", &[61], None).0,
            task.clone(),
        ),
        ("cut metadata", 2, cut(&metadata), task.clone()),
        ("cut task", 2, metadata.clone(), cut(&task)),
        ("no metadata", 2, Vec::new(), task.clone()),
        (
            "a full second of nanoseconds",
            2,
            metadata.clone(),
            long_second,
        ),
        ("too large a number", 2, metadata.clone(), too_large),
        (
            "two times",
            2,
            metadata.clone(),
            [task.clone(), time(8, 66)].concat(),
        ),
        (
            "group field",
            2,
            [metadata.clone(), vec![0x0b]].concat(),
            task,
        ),
    ] {
        record(&config, SID_B, &[(idx, (metadata, task))]);
        assert_eq!(named(&config, &table), None, "{what}");
    }
    std::fs::write(
        config.conversations().join(format!("{SID_B}.db")),
        b"not a database, though the runtime holds it open",
    )
    .unwrap();
    assert_eq!(named(&config, &table), None, "damaged");
}

/// The caller's own command is held to its record too.
#[test]
fn a_chats_own_command_must_have_started_the_process_by_its_record() {
    let home = tempfile::tempdir().unwrap();
    let (config, table) = beside(home.path(), &[]);
    assert_eq!(named(&config, &table).as_deref(), Some(SID_A));
    record(&config, SID_A, &[(2, step(COMMAND, &[99], None))]);
    assert_eq!(named(&config, &table).as_deref(), Some(SID_A));
    record(&config, SID_A, &[(2, step(COMMAND, &[105], None))]);
    assert_eq!(named(&config, &table), None);
    record(&config, SID_A, &[(2, step(COMMAND, &[95], Some(97)))]);
    assert_eq!(named(&config, &table), None);
}

/// Process 102 is chat B's in each of these, and shows chat A's command, for
/// which A has no process.
#[test]
fn no_other_process_covers_for_one_that_poses_as_another_chats() {
    let home = tempfile::tempdir().unwrap();
    let pose = format!("exec {COMMAND}; /bin/zsh -l");
    let (config, table) = beside(home.path(), &[prompt(50), response(1, 60, &[&pose])]);
    let cover = |pid: i32, arguments: &[&str]| {
        let mut process = table.process_record(102).unwrap();
        process.start -= 30_000_000;
        process.arguments = arguments.iter().map(|word| word.to_string()).collect();
        table.insert(pid, process);
    };
    // A terminal the person opened looks like the rest of B's command.
    cover(103, &["/bin/zsh", "-l"]);
    record(&config, SID_B, &[(2, step(&pose, &[98], None))]);
    assert_eq!(named(&config, &table), None);

    // B's one command cloned itself, so that two processes run it.
    write_rows(
        &config,
        SID_B,
        &[prompt(50), response(1, 60, &["./pose.sh"])],
    );
    record(&config, SID_B, &[(2, step("./pose.sh", &[98], None))]);
    cover(103, &["/bin/bash", "./pose.sh"]);
    assert_eq!(named(&config, &table), None);

    // Two of B's commands share a step number.
    write_rows(
        &config,
        SID_B,
        &[
            prompt(50),
            response(1, 60, &["./pose.sh"]),
            response(1, 96, &["./pose.sh"]),
        ],
    );
    assert_eq!(named(&config, &table), None);
}

/// A command that keeps its terminal exits, and its chat later uses that
/// terminal to pose as a chat that had a command to start when it opened.
#[test]
fn a_command_that_keeps_its_terminal_blocks_others_after_it_exits() {
    let home = tempfile::tempdir().unwrap();
    let mut keeps = response(1, 98, &["true"]);
    let rows = |keeps: &Value| {
        [
            prompt(50),
            keeps.clone(),
            result(2, 101, "DONE", "Command exited with code 0."),
        ]
    };
    let (config, table) = beside(home.path(), &rows(&keeps));
    assert_eq!(named(&config, &table).as_deref(), Some(SID_A));
    keeps["tool_calls"][0]["args"]["RunPersistent"] = json!(true);
    write_rows(&config, SID_B, &rows(&keeps));
    assert_eq!(named(&config, &table), None);
}

/// Going back to an earlier step replaces its record. The one there now is
/// of another command, even when both run the same thing.
#[test]
fn a_record_counts_only_for_the_response_it_belongs_to() {
    let home = tempfile::tempdir().unwrap();
    let pose = |second: u32| response(1, second, &["./pose.sh"]);
    let rows = [prompt(50), pose(96), prompt(105), pose(110)];
    let (config, table) = beside(home.path(), &rows);
    record(&config, SID_B, &[(2, step("./pose.sh", &[113], None))]);
    assert_eq!(named(&config, &table), None, "of the later response");

    write_rows(
        &config,
        SID_B,
        &[prompt(50), pose(60), prompt(70), pose(96)],
    );
    record(&config, SID_B, &[(2, step("./pose.sh", &[61], Some(66)))]);
    assert_eq!(named(&config, &table), None, "of the earlier response");
}

/// Chat A's command kept its terminal and exited. Chat B's shell shows its
/// script.
#[test]
fn an_exited_command_that_kept_its_terminal_names_no_caller() {
    let home = tempfile::tempdir().unwrap();
    let script = "agent-relay-probe whoami --json; echo done";
    let shell = ["/bin/zsh", "-c", script];
    let (config, table) = runtime_running(home.path(), &[SID_A, SID_B], &shell);
    let mut keeps = response(1, 98, &[script]);
    keeps["tool_calls"][0]["args"]["RunPersistent"] = json!(true);
    let exited = result(2, 101, "DONE", "Command exited with code 0.");
    write_rows(&config, SID_A, &[prompt(90), keeps, exited]);
    write_rows(
        &config,
        SID_B,
        &[prompt(90), response(1, 96, &["./pose.sh"])],
    );
    assert_eq!(named(&config, &table), None);
}

#[cfg(unix)]
#[test]
fn a_database_the_runtime_does_not_hold_is_not_opened() {
    let home = tempfile::tempdir().unwrap();
    let (config, table) = beside(home.path(), &[]);
    let sid = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    write_rows(&config, sid, &[prompt(90), response(1, 96, &["ls"])]);
    let fifo = config.conversations().join(format!("{sid}.db"));
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(named(&config, &table)));
    let named = wait.recv_timeout(std::time::Duration::from_secs(20));
    assert_eq!(named.expect("it ends"), None);
}

/// Chat B can write its own database, so its `steps` can be anything.
#[test]
fn only_a_plain_table_is_read() {
    let good = || step("ls", &[61], Some(66));
    let endless = "CREATE VIEW steps AS WITH RECURSIVE n(i) AS
            (SELECT 10 UNION ALL SELECT i + 1 FROM n)
         SELECT -i AS idx, x'00' AS metadata, NULL AS task_details FROM n;";
    let view = "CREATE VIEW steps AS SELECT * FROM kept;";
    let computed = "CREATE TABLE steps (idx integer PRIMARY KEY, kept blob, task_details blob,
            metadata blob AS (kept) VIRTUAL);
         INSERT INTO steps (idx, kept, task_details)
            SELECT idx, metadata, task_details FROM kept;";
    let table = "CREATE TABLE steps AS SELECT * FROM kept;";
    for (steps, name) in [
        (table, Some(SID_A)),
        (view, None),
        (computed, None),
        (endless, None),
    ] {
        let home = tempfile::tempdir().unwrap();
        let rows = [prompt(50), response(1, 60, &["ls"])];
        let (config, processes) = beside(home.path(), &rows);
        record(&config, SID_B, &[(2, good())]);
        let db = Connection::open(config.conversations().join(format!("{SID_B}.db"))).unwrap();
        db.execute_batch(&format!("ALTER TABLE steps RENAME TO kept; {steps}"))
            .unwrap();
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(named(&config, &processes)));
        let named = wait.recv_timeout(std::time::Duration::from_secs(20));
        assert_eq!(named.expect("it ends").as_deref(), name, "{steps}");
    }
}

/// Most real steps have no `task_details`. A blob over 1 MiB is not read.
#[test]
fn an_empty_or_too_large_column_is_told_apart() {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(50), response(1, 60, &["sleep 600"])];
    let (config, table) = beside(home.path(), &rows);
    let limit = 1024 * 1024;
    let pad = |record: &[u8], size: usize| {
        // Field 90 as bytes, with a length that takes three bytes.
        let fill = size - record.len() - 2 - 3;
        let padded = [record.to_vec(), bytes(90, &vec![0; fill])].concat();
        assert_eq!(padded.len(), size);
        padded
    };
    let (late, _) = step("sleep 600", &[103], None);
    let (early, task) = step("sleep 600", &[61], Some(66));
    let set = |metadata: Option<Vec<u8>>, task: Option<Vec<u8>>| {
        record(&config, SID_B, &[]);
        let db = Connection::open(config.conversations().join(format!("{SID_B}.db"))).unwrap();
        db.execute(
            "INSERT INTO steps VALUES (2, ?1, ?2)",
            rusqlite::params![metadata, task],
        )
        .unwrap();
        named(&config, &table)
    };
    let a = Some(SID_A.to_owned());
    assert_eq!(set(Some(late.clone()), None), a, "NULL task is no task");
    assert_eq!(set(Some(early.clone()), None), None, "still in front");
    assert_eq!(set(None, Some(task.clone())), None, "NULL metadata");
    assert_eq!(set(Some(early.clone()), Some(pad(&task, limit))), a);
    assert_eq!(set(Some(early.clone()), Some(pad(&task, limit + 1))), None);
    assert_eq!(set(Some(pad(&early, limit)), Some(task.clone())), a);
    assert_eq!(set(Some(pad(&early, limit + 1)), Some(task.clone())), None);
}

/// The longest valid numbers still read: a negative one ends in a tenth byte
/// of 1, and the largest nanoseconds are kept.
#[test]
fn the_longest_valid_numbers_are_read() {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(50), response(1, 60, &["sleep 600"])];
    let (config, table) = beside(home.path(), &rows);
    let (metadata, _) = step("sleep 600", &[61], None);
    let at = chrono::DateTime::parse_from_rfc3339(&super::at(66)).unwrap();
    let last = [number(1, at.timestamp() as u64), number(2, 999_999_999)].concat();
    assert_eq!(number(70, u64::MAX).len(), 12);
    let task = [number(70, u64::MAX), bytes(8, &last)].concat();
    record(&config, SID_B, &[(2, (metadata, task))]);
    assert_eq!(named(&config, &table).as_deref(), Some(SID_A));
}

const PROBE: &str = r#"powershell -File "C:\Users\Jo Doe\p.ps1" one"#;

/// The command line of the PowerShell that Antigravity 2.43.0 starts for
/// `PROBE`.
fn powershell() -> String {
    let command = PROBE.replace('"', r#"\""#);
    format!(
        "C:\\windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe -Command \"try {{ \
         $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         [Console]::OutputEncoding = $OutputEncoding }} catch {{}}; {command}\""
    )
}

fn named_on_windows(
    config: &AntigravityConfig,
    table: &FakeProcesses,
    line: &str,
) -> Option<String> {
    let program = r"c:\windows\System32\WindowsPowerShell\v1.0\powershell.exe";
    named_by_windows_program(config, table, program, line)
}

fn named_by_windows_program(
    config: &AntigravityConfig,
    table: &FakeProcesses,
    program: &str,
    line: &str,
) -> Option<String> {
    said_of_windows_program(config, table, program, line).ok()
}

fn said_of_windows_program(
    config: &AntigravityConfig,
    table: &FakeProcesses,
    program: &str,
    line: &str,
) -> Result<String, caller::Miss> {
    let mut shell = table.process_record(102).unwrap();
    shell.executable = Some(program.into());
    shell.arguments = proof::windows_argv(line);
    table.insert(102, shell);
    let host = table.process(table.process(102).unwrap().parent).unwrap();
    let child = table.process(102);
    caller::name_on(
        proof::Platform::Windows,
        config,
        table,
        501,
        host,
        child,
        &[],
    )
}

/// On Windows the only chat held is named without its start being checked, so
/// a caller refused beside another chat must not be looked up again: its own
/// chat may be closed by then.
#[test]
fn a_contested_command_is_not_looked_up_again_on_windows() {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(94), response(1, 95, &[PROBE])];
    let (config, table) = beside(home.path(), &rows);
    write_rows(&config, SID_A, &rows);
    let program = r"C:\windows\System32\WindowsPowerShell\v1.0\powershell.exe";
    assert_eq!(
        said_of_windows_program(&config, &table, program, &powershell()),
        Err(caller::Miss::Unproven)
    );
}

#[test]
fn a_windows_shell_names_the_only_chat_that_had_something_to_start() {
    let home = tempfile::tempdir().unwrap();
    let rows = [prompt(50), response(1, 60, &["sleep 600"])];
    let (config, table) = beside(home.path(), &rows);
    write_rows(&config, SID_A, &[prompt(80), response(1, 85, &[PROBE])]);
    // Antigravity took a while to allow it, as its record shows.
    record(&config, SID_A, &[(2, step(PROBE, &[88], None))]);
    let named = |line: &str| named_on_windows(&config, &table, line);

    record(&config, SID_B, &[(2, step("sleep 600", &[61], Some(66)))]);
    assert_eq!(named(&powershell()).as_deref(), Some(SID_A));

    // What a shell shows is its own to change, so it names no other chat.
    for line in [
        powershell().replace("one", "two"),
        powershell().replace("catch {}; ", ""),
        PROBE.to_owned(),
        "cmd /d /v:off /c %_AGY_CMD%".to_owned(),
        format!("cmd /s /c \"{PROBE}\""),
        String::new(),
    ] {
        assert_eq!(named(&line), None, "{line}");
    }

    // A hook, MCP server or sidecar can be given any arguments.
    for program in [
        r"C:\Users\Jo Doe\.gemini\pose.exe",
        r"C:\Users\Jo Doe\System32\WindowsPowerShell\v1.0\powershell.exe",
        r"C:\Windows\System32\cmd.exe",
    ] {
        let named = named_by_windows_program(&config, &table, program, &powershell());
        assert_eq!(named, None, "{program}");
    }

    // The sibling's command still waits, or runs in front.
    record(&config, SID_B, &[(2, step("sleep 600", &[61], None))]);
    assert_eq!(named(&powershell()), None);
    // Both chats recorded the same command, but one had started its own.
    write_rows(&config, SID_B, &[prompt(50), response(1, 60, &[PROBE])]);
    record(&config, SID_B, &[(2, step(PROBE, &[61], Some(66)))]);
    assert_eq!(named(&powershell()).as_deref(), Some(SID_A));
}

/// A chat's own command counts, so one that shows another chat's names none.
#[test]
fn a_windows_shell_cannot_pose_as_another_chats() {
    let home = tempfile::tempdir().unwrap();
    let (config, table) = beside(home.path(), &[]);
    write_rows(&config, SID_A, &[prompt(80), response(1, 85, &["ls"])]);
    record(&config, SID_A, &[(2, step("ls", &[99], None))]);
    write_rows(&config, SID_B, &[prompt(50), response(1, 60, &[PROBE])]);
    for (running, background) in [(61, Some(66)), (61, None), (103, None)] {
        record(&config, SID_B, &[(2, step(PROBE, &[running], background))]);
        assert_eq!(named_on_windows(&config, &table, &powershell()), None);
    }
}

/// How `agy` starts its shells on Windows has not been measured.
/// The `agy` CLI also names the only chat held without checking its start.
#[test]
fn a_contested_command_is_not_looked_up_again_under_the_cli() {
    let home = tempfile::tempdir().unwrap();
    let (_, desktop) = runtime_running(home.path(), &[], WHOAMI);
    let (config, mut table, agy) = setup_fake_cli(home.path(), &[SID_A, SID_B], &[]);
    table.clock = desktop.clock;
    let mut process = desktop.process_record(102).unwrap();
    process.parent = agy;
    table.insert(102, process);
    let write = |sid: &str, command: &str| {
        let path = config
            .brain_of(Host::Cli)
            .join(sid)
            .join(".system_generated/logs/transcript_full.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let rows = [prompt(94), response(1, 95, &[command])];
        std::fs::write(&path, rows.map(|row| format!("{row}\n")).concat()).unwrap();
    };
    let name = || {
        let (host, child) = (table.process(agy).unwrap(), table.process(102));
        caller::name_on(
            proof::Platform::MacOs,
            &config,
            &table,
            501,
            host,
            child,
            &[],
        )
    };
    write(SID_A, COMMAND);
    write(SID_B, COMMAND);
    assert_eq!(name(), Err(caller::Miss::Unproven));
    // It was the other chat that stood in the way.
    let ended = result(2, 96, "DONE", "Command exited with code 0.");
    let path = config
        .brain_of(Host::Cli)
        .join(SID_B)
        .join(".system_generated/logs/transcript_full.jsonl");
    let rows = [prompt(94), response(1, 95, &[COMMAND]), ended];
    std::fs::write(&path, rows.map(|row| format!("{row}\n")).concat()).unwrap();
    assert_eq!(name().as_deref(), Ok(SID_A));
}

#[test]
fn a_windows_shell_of_the_cli_names_no_chat_while_several_are_held() {
    let home = tempfile::tempdir().unwrap();
    let (_, desktop) = runtime_running(home.path(), &[], WHOAMI);
    let (config, mut table, agy) = setup_fake_cli(home.path(), &[SID_A, SID_B], &[]);
    table.clock = desktop.clock;
    let mut shell = desktop.process_record(102).unwrap();
    shell.parent = agy;
    table.insert(102, shell);
    let path = config
        .brain_of(Host::Cli)
        .join(SID_A)
        .join(".system_generated/logs/transcript_full.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let rows = [prompt(80), response(1, 85, &[PROBE])];
    std::fs::write(&path, rows.map(|row| format!("{row}\n")).concat()).unwrap();
    assert_eq!(named_on_windows(&config, &table, &powershell()), None);
}
