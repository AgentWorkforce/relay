use super::*;
use crate::relay::process::{FakeProcess, FakeProcesses};
use std::sync::{Arc, Barrier};

const SESSION: &str = "native-test";
const MESSAGE: &str = "message-1";
const TEXT: &str = "[via Agent Relay] harmless test";

struct ClockReset(u64);
impl Drop for ClockReset {
    fn drop(&mut self) {
        CLOCK_OFFSET.with(|v| v.set(self.0));
    }
}
fn advance_clock(by: u64) -> ClockReset {
    ClockReset(CLOCK_OFFSET.with(|v| {
        let previous = v.get();
        v.set(previous + by);
        previous
    }))
}

fn config(home: &Path) -> DevinConfig {
    {
        let config = DevinConfig::from_env(&|_| None, home);
        private_fs::create_private_dir_all(&config.data_dir).unwrap();
        config
    }
}

fn processes() -> FakeProcesses {
    let table = FakeProcesses::default();
    for pid in [40, 41, 42] {
        table.insert(
            pid,
            FakeProcess {
                uid: crate::relay::peer::current_uid(),
                parent: if pid == 42 { 40 } else { 0 },
                start: pid as u64,
                ..Default::default()
            },
        );
    }
    table
}

fn consumer(table: &FakeProcesses, generation: &str) -> Consumer {
    Consumer::acp(
        table.process(40).unwrap(),
        table.process(41).unwrap(),
        table.process(42).unwrap(),
        generation,
    )
    .unwrap()
}

fn stage(config: &DevinConfig, message: &str, text: &str) -> PathBuf {
    private_dir(&config.inbox()).unwrap();
    let path = config.inbox().join(message_file(SESSION, message));
    crate::platform::fs::write_private(&path, text.as_bytes()).unwrap();
    path
}

#[test]
fn pending_is_read_only_even_when_a_poll_is_cancelled() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    assert!(!pending_exact(&config, SESSION, MESSAGE).unwrap());
    assert!(!config.inbox().exists());
    let staged = stage(&config, MESSAGE, TEXT);
    assert!(pending_exact(&config, SESSION, MESSAGE).unwrap());
    assert_eq!(std::fs::read_to_string(staged).unwrap(), TEXT);
    assert!(!config.inbox().join(CLAIMED).exists());
    assert!(!config.inbox().join(".claim.lock").exists());
}

#[test]
fn exact_claim_refuses_another_controllers_content_without_consuming() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let staged = stage(&config, MESSAGE, TEXT);
    let table = processes();
    assert!(claim_exact(
        &config,
        SESSION,
        MESSAGE,
        "different workspace",
        &consumer(&table, "one")
    )
    .is_err());
    assert_eq!(std::fs::read_to_string(staged).unwrap(), TEXT);
    assert_eq!(
        std::fs::read_dir(config.inbox().join(CLAIMED))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn two_consumers_cannot_take_the_same_delivery() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let barrier = Arc::new(Barrier::new(2));
    let jobs: Vec<_> = ["one", "two"]
        .into_iter()
        .map(|generation| {
            let (config, barrier, owner) = (
                config.clone(),
                barrier.clone(),
                consumer(&table, generation),
            );
            std::thread::spawn(move || {
                barrier.wait();
                claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
                    .unwrap()
                    .is_some()
            })
        })
        .collect();
    assert_eq!(
        jobs.into_iter()
            .map(|j| j.join().unwrap())
            .filter(|won| *won)
            .count(),
        1
    );
}

#[test]
fn hook_and_acp_share_one_exclusive_claim() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let acp = consumer(&table, "one");
    let hook = Consumer::Hook {
        process: table.process(40).unwrap().into(),
    };
    let barrier = Arc::new(Barrier::new(2));
    let jobs: Vec<_> = [acp, hook]
        .into_iter()
        .map(|owner| {
            let (config, barrier) = (config.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                if matches!(owner, Consumer::Hook { .. }) {
                    claim_in(&config.inbox(), SESSION, &owner, 32)
                        .unwrap()
                        .len()
                } else {
                    usize::from(
                        claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
                            .unwrap()
                            .is_some(),
                    )
                }
            })
        })
        .collect();
    assert_eq!(
        jobs.into_iter().map(|j| j.join().unwrap()).sum::<usize>(),
        1
    );
}

#[test]
fn a_live_claim_waits_and_a_replaced_process_is_explicitly_in_doubt() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Accepted(_))
    ));
    table.insert(
        40,
        FakeProcess {
            uid: crate::relay::peer::current_uid(),
            start: 999,
            ..Default::default()
        },
    );
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
    assert!(
        claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "two"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn controller_restart_does_not_replay_an_old_helpers_claim() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    table.insert(
        41,
        FakeProcess {
            uid: crate::relay::peer::current_uid(),
            start: 999,
            ..Default::default()
        },
    );
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
}

#[test]
fn a_dead_owned_child_cannot_leave_a_claim_looking_deliverable() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    table.remove(42);
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
}

#[test]
fn a_generation_change_can_be_marked_in_doubt_while_all_processes_are_live() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    in_doubt(&config, &claim.receipt).unwrap();
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
    assert!(
        claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "two"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_unsubmitted_claim_cannot_wait_or_submit_forever() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    let _clock = advance_clock(SUBMIT_WITHIN.as_millis() as u64 + 1);
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
    assert!(submitted(&config, &claim.receipt).is_err());
    assert!(
        claim.path.exists(),
        "a deadline must never drop or requeue an uncertain message"
    );
    assert!(
        claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_submitted_live_turn_has_no_age_based_cancellation() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    let _clock = advance_clock(SUBMIT_WITHIN.as_millis() as u64 + 1);
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Accepted(_))
    ));
}

#[test]
fn cleanup_debris_cannot_replay_after_tombstone_retention() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    let owner = consumer(&table, "one");
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
        .unwrap()
        .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    delivered(&config, &claim.receipt).unwrap();
    // Simulate a staged directory entry that survived a cleanup/fsync failure.
    stage(&config, MESSAGE, TEXT);
    File::options()
        .write(true)
        .open(&claim.path)
        .unwrap()
        .set_modified(SystemTime::now() - TOMBSTONE_FOR - Duration::from_secs(1))
        .unwrap();
    stage(&config, "next", TEXT);
    claim_exact(&config, SESSION, "next", TEXT, &owner)
        .unwrap()
        .unwrap();
    assert!(
        claim.path.exists(),
        "a tombstone still shielding staged bytes must not age out"
    );
    let hook = Consumer::Hook {
        process: table.process(40).unwrap().into(),
    };
    assert!(claim_in(&config.inbox(), SESSION, &hook, 32)
        .unwrap()
        .is_empty());
    assert_eq!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Delivered)
    );
}

#[test]
fn only_settled_tombstones_past_the_replay_horizon_are_pruned() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    let owner = consumer(&table, "one");
    stage(&config, MESSAGE, TEXT);
    let settled = claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
        .unwrap()
        .unwrap();
    submitted(&config, &settled.receipt).unwrap();
    delivered(&config, &settled.receipt).unwrap();
    stage(&config, "uncertain", TEXT);
    let uncertain = claim_exact(&config, SESSION, "uncertain", TEXT, &owner)
        .unwrap()
        .unwrap();
    in_doubt(&config, &uncertain.receipt).unwrap();
    let old = SystemTime::now() - TOMBSTONE_FOR - Duration::from_secs(1);
    for path in [&settled.path, &uncertain.path] {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    stage(&config, "next", TEXT);
    claim_exact(&config, SESSION, "next", TEXT, &owner)
        .unwrap()
        .unwrap();
    assert!(!settled.path.exists());
    assert!(uncertain.path.exists());
}

#[test]
fn only_a_correlated_submission_can_complete_and_terminal_records_drop_text() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    assert!(delivered(&config, &claim.receipt).is_err());
    let mut wrong = claim.receipt.clone();
    wrong.consumer = consumer(&table, "two");
    assert!(submitted(&config, &wrong).is_err());
    submitted(&config, &claim.receipt).unwrap();
    delivered(&config, &claim.receipt).unwrap();
    delivered(&config, &claim.receipt).unwrap();
    assert_eq!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Delivered)
    );
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, "changed"),
        Some(InjectOutcome::Refused(_))
    ));
    let record = open_record(&claim.path, false)
        .and_then(|mut f| read_record(&mut f, SESSION, &message_file(SESSION, MESSAGE)))
        .unwrap();
    assert!(record.text.is_none());
}

#[test]
fn uncertain_and_confirmed_non_submission_are_both_visible_and_not_requeued() {
    for ambiguous in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        stage(&config, MESSAGE, TEXT);
        let table = processes();
        let owner = consumer(&table, "one");
        let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
            .unwrap()
            .unwrap();
        if ambiguous {
            in_doubt(&config, &claim.receipt).unwrap();
        } else {
            undelivered(&config, &claim.receipt).unwrap();
        }
        let outcome = observe_claim(&config, &table, SESSION, MESSAGE, TEXT).unwrap();
        assert!(if ambiguous {
            matches!(outcome, InjectOutcome::InDoubt(_))
        } else {
            matches!(outcome, InjectOutcome::Refused(_))
        });
        assert!(claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
            .unwrap()
            .is_none());
        assert!(!pending_exact(&config, SESSION, MESSAGE).unwrap());
    }
}

#[test]
fn a_corrupted_claim_is_not_staged_or_printed_again() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let owner = consumer(&table, "one");
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
        .unwrap()
        .unwrap();
    std::fs::write(claim.path, b"{").unwrap();
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
    assert!(claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
        .unwrap()
        .is_none());
}

#[test]
fn a_hook_settles_only_its_own_written_answer() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let owner = Consumer::Hook {
        process: table.process(40).unwrap().into(),
    };
    let claims = claim_in(&config.inbox(), SESSION, &owner, 1).unwrap();
    settle_hook(&claims[0].path).unwrap();
    assert_eq!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Delivered)
    );
    assert!(config
        .inbox()
        .join(super::super::DRAINED_DIR)
        .join(message_file(SESSION, MESSAGE))
        .exists());
    stage(&config, "second", TEXT);
    let acp = claim_exact(&config, SESSION, "second", TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    assert!(settle_hook(&acp.path).is_err());
}

#[cfg(unix)]
#[test]
fn staged_symlinks_never_supply_message_text() {
    use std::os::unix::fs::symlink;
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    private_dir(&config.inbox()).unwrap();
    let target = home.path().join("unrelated");
    std::fs::write(&target, TEXT).unwrap();
    symlink(&target, config.inbox().join(message_file(SESSION, MESSAGE))).unwrap();
    assert!(claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "one")
    )
    .is_err());
    assert_eq!(std::fs::read_to_string(target).unwrap(), TEXT);
}

#[cfg(windows)]
#[test]
fn windows_existing_claim_is_never_overwritten() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let table = processes();
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    let before = std::fs::read(&claim.path).unwrap();
    assert_eq!(
        create_claim_file(&claim.path).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    stage(&config, MESSAGE, "replacement");
    assert!(claim_exact(
        &config,
        SESSION,
        MESSAGE,
        "replacement",
        &consumer(&table, "two")
    )
    .unwrap()
    .is_none());
    assert_eq!(std::fs::read(claim.path).unwrap(), before);
}

#[test]
fn bad_staged_files_do_not_strand_earlier_or_starve_later_hook_messages() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    let hook = Consumer::Hook {
        process: table.process(40).unwrap().into(),
    };
    let first = stage(&config, "good-first", "first");
    File::options()
        .write(true)
        .open(&first)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    // More than a batch of bad entries must not starve the valid tail.
    for n in 0..MAX_BATCH + 1 {
        let bad = stage(&config, &format!("bad-{n}"), "");
        File::options()
            .write(true)
            .open(&bad)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(2))
            .unwrap();
    }
    stage(&config, "bad-large", &"x".repeat(MAX_TEXT as usize + 1));
    let last = stage(&config, "good-last", "last");
    File::options()
        .write(true)
        .open(&last)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(1))
        .unwrap();
    let claims = claim_in(&config.inbox(), SESSION, &hook, MAX_BATCH).unwrap();
    assert_eq!(
        claims.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
        vec!["first", "last"]
    );
    for claim in claims {
        settle_hook(&claim.path).unwrap();
        assert_eq!(
            observe(
                &config.inbox(),
                &table,
                SESSION,
                &claim.receipt.file,
                &claim.text
            ),
            Some(InjectOutcome::Delivered)
        );
    }
}

#[test]
fn a_slow_advisory_does_not_expire_a_positively_written_hook_answer() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    let hook = Consumer::Hook {
        process: table.process(40).unwrap().into(),
    };
    stage(&config, MESSAGE, TEXT);
    let claim = claim_in(&config.inbox(), SESSION, &hook, 1)
        .unwrap()
        .pop()
        .unwrap();
    let _clock = advance_clock(SUBMIT_WITHIN.as_millis() as u64 + 1);
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Accepted(_))
    ));
    settle_hook(&claim.path).unwrap();
    assert_eq!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Delivered)
    );
}

#[test]
fn a_second_publication_failure_returns_earlier_claims_and_continues_the_batch() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    let hook = Consumer::Hook {
        process: table.process(40).unwrap().into(),
    };
    let paths = [
        stage(&config, "one", "first"),
        stage(&config, "two", "second"),
        stage(&config, "three", "third"),
    ];
    let mut calls = 0;
    let claims = claim_using(
        &config.inbox(),
        SESSION,
        &hook,
        paths.to_vec(),
        None,
        MAX_BATCH,
        &mut |file, record, directory| {
            calls += 1;
            if calls == 2 {
                return Err(io::Error::other("synthetic publication failure"));
            }
            publish_record(file, record, directory)
        },
    )
    .unwrap();
    assert_eq!(
        claims.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
        vec!["first", "third"]
    );
    assert!(matches!(
        observe_claim(&config, &table, SESSION, "two", "second"),
        Some(InjectOutcome::InDoubt(_))
    ));
    for claim in claims {
        settle_hook(&claim.path).unwrap();
    }
    assert_eq!(
        observe_claim(&config, &table, SESSION, "one", "first"),
        Some(InjectOutcome::Delivered)
    );
}

#[test]
fn claim_liveness_bypasses_a_stale_process_snapshot() {
    use crate::relay::process::ProcessSnapshot;
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = Arc::new(processes());
    let snapshot = ProcessSnapshot::with_window(table.clone(), Duration::from_secs(3600));
    let owner = consumer(&table, "one");
    assert!(owner.live(&snapshot));
    // Explicitly warm the view; live() must continue using its uncached table.
    assert!(snapshot.process(42).is_some());
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
        .unwrap()
        .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    table.insert(
        42,
        FakeProcess {
            uid: crate::relay::peer::current_uid(),
            parent: 40,
            start: 999,
            ..Default::default()
        },
    );
    assert_ne!(snapshot.process(42), table.process(42));
    assert!(matches!(
        observe_claim(&config, &snapshot, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
}

#[test]
fn regenerated_reply_hints_preserve_receipts_but_changed_bodies_are_refused() {
    use crate::relay::delivery::policy::{injected_text, Delivery};
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    let mut delivery = Delivery {
        message_id: MESSAGE.into(),
        text: Some("original body".into()),
        ..Default::default()
    };
    let old = injected_text(
        &delivery,
        "target",
        false,
        Some("[reply: old socket command]"),
    );
    let new_hint = injected_text(
        &delivery,
        "target",
        false,
        Some("[reply: new token command]"),
    );
    delivery.text = Some("changed body".into());
    let changed = injected_text(
        &delivery,
        "target",
        false,
        Some("[reply: new token command]"),
    );
    assert_eq!(body_digest(&old), body_digest(&new_hint));
    assert_ne!(body_digest(&old), body_digest(&changed));
    let staged = stage(&config, MESSAGE, &old);
    assert!(staged_body_matches(&staged, &new_hint).unwrap());
    assert!(!staged_body_matches(&staged, &changed).unwrap());
    let hook = Consumer::Hook {
        process: table.process(40).unwrap().into(),
    };
    let claim = claim_in(&config.inbox(), SESSION, &hook, 1)
        .unwrap()
        .pop()
        .unwrap();
    settle_hook(&claim.path).unwrap();
    let _route = route_lock(&config.inbox()).unwrap();
    assert_eq!(
        observe_source_locked(
            &config.inbox(),
            &table,
            SESSION,
            &message_file(SESSION, MESSAGE),
            &new_hint
        ),
        Some(InjectOutcome::Delivered)
    );
    assert!(matches!(
        observe_source_locked(
            &config.inbox(),
            &table,
            SESSION,
            &message_file(SESSION, MESSAGE),
            &changed
        ),
        Some(InjectOutcome::Refused(_))
    ));
    drop(_route);
    // Private consumers still verify the entire exact original rendered text.
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, &new_hint),
        Some(InjectOutcome::Refused(_))
    ));
}

#[test]
fn source_route_selection_and_claims_share_the_same_lock() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    stage(&config, MESSAGE, TEXT);
    let owner = consumer(&table, "one");
    let lock = route_lock(&config.inbox()).unwrap();
    let second = journal_lock_probe(&config.inbox());
    assert!(private_fs::lock_held(
        &second.try_lock_exclusive().unwrap_err()
    ));
    drop(lock);
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
        .unwrap()
        .unwrap();
    let _route = route_lock(&config.inbox()).unwrap();
    assert!(matches!(
        observe_source_locked(
            &config.inbox(),
            &table,
            SESSION,
            &message_file(SESSION, MESSAGE),
            TEXT
        ),
        Some(InjectOutcome::Accepted(_))
    ));
    assert!(!config.inbox().join(message_file(SESSION, MESSAGE)).exists());
    assert!(!claim.text.is_empty());
}
fn journal_lock_probe(inbox: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(inbox.join(".claim.lock"))
        .unwrap()
}

#[test]
fn an_oversized_backlog_drains_oldest_messages_instead_of_blocking() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    private_dir(&config.inbox()).unwrap();
    for n in 0..MAX_CLAIMS + 1 {
        std::fs::write(
            config
                .inbox()
                .join(message_file(SESSION, &format!("mail-{n:05}"))),
            "valid",
        )
        .unwrap();
    }
    let hook = Consumer::Hook {
        process: processes().process(40).unwrap().into(),
    };
    let claims = claim_in(&config.inbox(), SESSION, &hook, MAX_BATCH).unwrap();
    assert_eq!(claims.len(), MAX_BATCH);
    assert_eq!(
        std::fs::read_dir(config.inbox())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|e| e == "msg"))
            .count(),
        MAX_CLAIMS + 1 - MAX_BATCH
    );
}

#[test]
fn repeated_settlement_never_rewrites_the_durable_terminal_record() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    delivered(&config, &claim.receipt).unwrap();
    let file = File::options().write(true).open(&claim.path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    stage(&config, MESSAGE, TEXT);
    delivered(&config, &claim.receipt).unwrap();
    assert_eq!(
        std::fs::metadata(&claim.path).unwrap().modified().unwrap(),
        SystemTime::UNIX_EPOCH + Duration::from_secs(1)
    );
    assert!(!config.inbox().join(message_file(SESSION, MESSAGE)).exists());
}

#[test]
fn uncertainty_keeps_the_replay_fence_without_retaining_message_text() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    in_doubt(&config, &claim.receipt).unwrap();
    let record = open_record(&claim.path, false)
        .and_then(|mut f| read_record(&mut f, SESSION, &message_file(SESSION, MESSAGE)))
        .unwrap();
    assert!(record.text.is_none());
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
}

#[test]
fn empty_message_ids_cannot_take_a_new_or_legacy_handoff() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    assert!(claim_exact(&config, SESSION, "", TEXT, &consumer(&table, "one")).is_err());
    assert!(pending_exact(&config, SESSION, "").is_err());
    assert!(matches!(
        super::super::send(
            &config,
            &table,
            crate::relay::peer::current_uid(),
            SESSION,
            "",
            TEXT
        ),
        InjectOutcome::Refused(_)
    ));
    assert!(!config.inbox().exists());
}

#[test]
fn exclusive_claim_creation_cannot_overwrite_an_existing_file() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("claim");
    std::fs::write(&file, "original").unwrap();
    assert_eq!(
        create_claim_file(&file).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
}

#[test]
fn a_full_replay_fence_journal_backpressures_without_dropping_mail_or_old_fences() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    delivered(&config, &claim.receipt).unwrap();
    let directory = config.inbox().join(CLAIMED);
    // Include unreadable retained fences as well as the confirmed terminal
    // receipt above. Neither kind can be evicted just to admit new work.
    for n in 1..MAX_CLAIMS {
        let name = message_file(SESSION, &format!("fence-{n}"));
        std::fs::write(directory.join(&name), b"retained replay fence").unwrap();
    }
    let next = stage(&config, "new-message", "new text");
    let error = claim_exact(
        &config,
        SESSION,
        "new-message",
        "new text",
        &consumer(&table, "one"),
    )
    .err()
    .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(std::fs::read_to_string(next).unwrap(), "new text");
    {
        let _route = route_lock(&config.inbox()).unwrap();
        assert!(matches!(
            capacity_outcome(&config.inbox()),
            Some(InjectOutcome::Waiting(_))
        ));
    }
    #[cfg(unix)]
    assert!(matches!(
        super::super::send(
            &config,
            &table,
            crate::relay::peer::current_uid(),
            SESSION,
            "new-message",
            "new text"
        ),
        InjectOutcome::Accepted(_)
    ));
    assert_eq!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Delivered)
    );
    assert_eq!(std::fs::read_dir(directory).unwrap().count(), MAX_CLAIMS);
}

#[test]
fn a_sender_cannot_hide_changed_text_behind_an_imitated_closing_line() {
    use crate::relay::delivery::policy::{injected_text, Delivery};
    let mut delivery = Delivery {
        message_id: MESSAGE.into(),
        text: Some("first".into()),
        ..Default::default()
    };
    let framed = injected_text(&delivery, "target", false, None);
    let close = framed.lines().last().unwrap();
    delivery.text = Some(format!("first\n{close}\nold tail"));
    let first = injected_text(&delivery, "target", false, Some("[reply: old]"));
    delivery.text = Some(format!("first\n{close}\nchanged tail"));
    let second = injected_text(&delivery, "target", false, Some("[reply: new]"));
    assert_ne!(body_digest(&first), body_digest(&second));
}

#[test]
fn a_retry_syncs_existing_ancestors_after_an_earlier_partial_creation_failure() {
    let home = tempfile::tempdir().unwrap();
    let parent = home.path().join("one");
    let path = parent.join("two/inbox");
    let mut first = Vec::new();
    assert!(private_dir_with(&path, home.path(), |directory| {
        first.push(directory.to_path_buf());
        if directory == parent {
            return Err(io::Error::other("synthetic ancestor fsync failure"));
        }
        Ok(())
    })
    .is_err());
    assert!(
        path.exists(),
        "the failed attempt already created every ancestor"
    );
    let mut retry = Vec::new();
    private_dir_with(&path, home.path(), |directory| {
        retry.push(directory.to_path_buf());
        Ok(())
    })
    .unwrap();
    let expected = vec![
        home.path().to_path_buf(),
        parent.clone(),
        parent.join("two"),
        path.clone(),
    ];
    assert_eq!(
        retry, expected,
        "existence must never bypass an earlier failed parent sync"
    );
    assert!(first.contains(&parent));
}

#[test]
fn unreadable_staging_is_an_io_error_instead_of_a_verified_body_mismatch() {
    let home = tempfile::tempdir().unwrap();
    let missing = home.path().join("missing");
    assert_eq!(
        staged_body_matches(&missing, TEXT).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    #[cfg(unix)]
    {
        let config = config(home.path());
        private_dir(&config.inbox().join(message_file(SESSION, MESSAGE))).unwrap();
        assert!(matches!(
            super::super::send(
                &config,
                &processes(),
                crate::relay::peer::current_uid(),
                SESSION,
                MESSAGE,
                TEXT
            ),
            InjectOutcome::Retry(_)
        ));
    }
}

#[test]
fn oversized_legacy_mail_is_recoverable_and_no_longer_blocks_hook_scans() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let text = "x".repeat(MAX_TEXT as usize + 1);
    let old = stage(&config, "oversized", &text);
    stage(&config, "small", "deliver this");
    let owner = Consumer::Hook {
        process: processes().process(40).unwrap().into(),
    };
    let claims = claim_in(&config.inbox(), SESSION, &owner, MAX_BATCH).unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].text, "deliver this");
    assert!(!old.exists());
    let recovered: Vec<_> = std::fs::read_dir(config.inbox())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".oversized-"))
        .collect();
    assert_eq!(recovered.len(), 1);
    assert_eq!(std::fs::read_to_string(recovered[0].path()).unwrap(), text);
    assert_eq!(
        recovery::oversized(&config.inbox(), &old).unwrap(),
        Some(recovered[0].path())
    );
}

#[test]
fn uncertain_claim_text_is_scrubbed_only_after_definitive_abandonment() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    table.remove(40); // An unavailable lookup alone is not proof of death.
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
    let read = || {
        open_record(&claim.path, false)
            .and_then(|mut f| read_record(&mut f, SESSION, &message_file(SESSION, MESSAGE)))
            .unwrap()
    };
    assert!(read().text.is_some());
    table.gone.lock().unwrap().insert(40);
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
    assert!(read().text.is_none());
    assert!(claim.path.exists());
}

#[test]
fn retained_marker_collision_preserves_both_originals() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let text = "x".repeat(MAX_TEXT as usize + 1);
    let staged = stage(&config, "oversized", &text);
    let marker = recovery::retained_path(
        &config.inbox(),
        staged.file_name().unwrap().to_str().unwrap(),
    );
    std::fs::write(&marker, "earlier retained bytes").unwrap();
    assert_eq!(
        recovery::oversized(&config.inbox(), &staged).unwrap(),
        Some(marker.clone())
    );
    assert_eq!(std::fs::read_to_string(staged).unwrap(), text);
    assert_eq!(
        std::fs::read_to_string(marker).unwrap(),
        "earlier retained bytes"
    );
}

#[cfg(unix)]
#[test]
fn owned_unlistable_ancestors_above_the_vendor_anchor_are_not_opened() {
    use std::os::unix::fs::PermissionsExt;
    if crate::relay::peer::current_uid() == 0 {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let protected = home.path().join("protected");
    let config = config(&protected);
    std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o300)).unwrap();
    let result = private_dir(&config.inbox());
    std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o700)).unwrap();
    result.unwrap();
    assert!(private_dir_with(&config.inbox(), &config.data_dir, |p| {
        if p == config.data_dir {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "anchor sync required",
            ))
        } else {
            Ok(())
        }
    })
    .is_err());
}

#[test]
fn missing_vendor_anchor_is_not_created_by_core() {
    let home = tempfile::tempdir().unwrap();
    let config = DevinConfig::from_env(&|_| None, home.path());
    assert!(private_dir(&config.inbox()).is_err());
    assert!(!config.data_dir.exists());
}

#[test]
fn an_invalid_claim_directory_is_not_treated_as_available_capacity() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    private_dir(&config.inbox()).unwrap();
    assert!(capacity_locked(&config.inbox()).unwrap());
    std::fs::write(config.inbox().join(CLAIMED), "not a directory").unwrap();
    assert!(capacity_locked(&config.inbox()).is_err());
    assert!(matches!(
        capacity_outcome(&config.inbox()),
        Some(InjectOutcome::Retry(_))
    ));
}

#[cfg(unix)]
#[test]
fn inaccessible_claim_and_recovery_directories_preserve_the_error_signal() {
    use std::os::unix::fs::PermissionsExt;
    if crate::relay::peer::current_uid() == 0 {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let directory = config.inbox().join(CLAIMED);
    private_dir(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o000)).unwrap();
    let capacity = capacity_locked(&config.inbox());
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        capacity.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    std::fs::set_permissions(config.inbox(), std::fs::Permissions::from_mode(0o000)).unwrap();
    let recovered = recovery::retained(&config.inbox(), &message_file(SESSION, MESSAGE));
    std::fs::set_permissions(config.inbox(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        recovered.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn a_future_monotonic_stamp_keeps_uncertainty_nonterminal() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(&config, SESSION, MESSAGE, TEXT, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    let mut record = open_record(&claim.path, false)
        .and_then(|mut f| read_record(&mut f, SESSION, &message_file(SESSION, MESSAGE)))
        .unwrap();
    record.claimed_tick_ms = monotonic_ms().unwrap() + 60_000;
    std::fs::write(&claim.path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(matches!(
        observe_claim(&config, &table, SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::InDoubt(_))
    ));
    let record = open_record(&claim.path, false)
        .and_then(|mut f| read_record(&mut f, SESSION, &message_file(SESSION, MESSAGE)))
        .unwrap();
    assert_eq!(record.state, State::Claimed);
    assert!(record.text.is_some());
    assert!(submitted(&config, &claim.receipt).is_err());
}

#[test]
fn root_recovery_markers_are_never_claimed_printed_or_counted() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let text = "x".repeat(MAX_TEXT as usize + 1);
    let staged = stage(&config, "oversized", &text);
    let marker = recovery::oversized(&config.inbox(), &staged)
        .unwrap()
        .unwrap();
    let owner = Consumer::Hook {
        process: processes().process(40).unwrap().into(),
    };
    assert!(claim_in(&config.inbox(), SESSION, &owner, MAX_BATCH)
        .unwrap()
        .is_empty());
    assert!(super::super::hook_answer_in(
        &config.inbox(),
        &serde_json::json!({"hook_event_name":"PreToolUse","session_id":SESSION})
    )
    .is_none());
    assert!(capacity_locked(&config.inbox()).unwrap());
    assert!(!config.inbox().join(CLAIMED).exists());
    assert_eq!(std::fs::read_to_string(marker).unwrap(), text);
}

#[cfg(unix)]
#[test]
fn existing_receipts_and_staging_survive_a_larger_regenerated_hint() {
    use crate::relay::delivery::policy::{injected_text, Delivery};
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let table = processes();
    let delivery = Delivery {
        message_id: MESSAGE.into(),
        text: Some("body".into()),
        ..Default::default()
    };
    let old = injected_text(&delivery, "target", false, Some("short hint"));
    let large = injected_text(
        &delivery,
        "target",
        false,
        Some(&"h".repeat(MAX_TEXT as usize + 1)),
    );
    stage(&config, MESSAGE, &old);
    let send = || {
        super::super::send(
            &config,
            &table,
            crate::relay::peer::current_uid(),
            SESSION,
            MESSAGE,
            &large,
        )
    };
    assert!(matches!(send(), InjectOutcome::Accepted(_)));
    let claim = claim_exact(&config, SESSION, MESSAGE, &old, &consumer(&table, "one"))
        .unwrap()
        .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    delivered(&config, &claim.receipt).unwrap();
    assert!(matches!(send(), InjectOutcome::Delivered));
}

#[cfg(unix)]
#[test]
fn a_shorter_hint_does_not_bypass_retained_oversized_legacy_mail() {
    use crate::relay::delivery::policy::{injected_text, Delivery};
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let delivery = Delivery {
        message_id: MESSAGE.into(),
        text: Some("body".into()),
        ..Default::default()
    };
    let large = injected_text(
        &delivery,
        "target",
        false,
        Some(&"h".repeat(MAX_TEXT as usize + 1)),
    );
    let small = injected_text(&delivery, "target", false, None);
    let staged = stage(&config, MESSAGE, &large);
    assert!(matches!(
        super::super::send(
            &config,
            &processes(),
            crate::relay::peer::current_uid(),
            SESSION,
            MESSAGE,
            &small
        ),
        InjectOutcome::Refused(_)
    ));
    assert!(!staged.exists());
    assert!(
        recovery::retained(&config.inbox(), &message_file(SESSION, MESSAGE))
            .unwrap()
            .is_some()
    );
}

#[test]
fn current_policy_claim_check_follows_journal_acquisition_and_denial_preserves_staged_bytes() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let staged = stage(&config, MESSAGE, TEXT);
    let owner = consumer(&processes(), "one");
    let journal = journal_lock(&config.inbox(), true).unwrap();
    let allowed = Arc::new(AtomicBool::new(true));
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let (checked_tx, checked_rx) = mpsc::channel();
    let job = {
        let (config, allowed) = (config.clone(), allowed.clone());
        std::thread::spawn(move || {
            let acquired = Arc::new(AtomicBool::new(false));
            let observed = acquired.clone();
            test_sync::set_journal(move |locked| {
                if locked {
                    observed.store(true, Ordering::SeqCst);
                } else {
                    started_tx.send(()).unwrap();
                    continue_rx.recv().unwrap();
                }
            });
            claim_exact_if(&config, SESSION, MESSAGE, TEXT, &owner, || {
                assert!(
                    acquired.load(Ordering::SeqCst),
                    "policy callback ran before journal acquisition"
                );
                checked_tx.send(()).unwrap();
                allowed.load(Ordering::SeqCst)
            })
        })
    };
    started_rx.recv().unwrap();
    allowed.store(false, Ordering::SeqCst);
    drop(journal);
    continue_tx.send(()).unwrap();
    assert!(job.join().unwrap().unwrap().is_none());
    checked_rx.recv().unwrap();
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), TEXT);
    assert!(!config
        .inbox()
        .join(CLAIMED)
        .join(message_file(SESSION, MESSAGE))
        .exists());
    assert!(pending_exact(&config, SESSION, MESSAGE).unwrap());
}

#[test]
fn current_policy_submit_check_follows_journal_acquisition_and_denial_keeps_claimed_state() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "one"),
    )
    .unwrap()
    .unwrap();
    let before = std::fs::read(&claim.path).unwrap();
    let journal = journal_lock(&config.inbox(), true).unwrap();
    let allowed = Arc::new(AtomicBool::new(true));
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let (checked_tx, checked_rx) = mpsc::channel();
    let job = {
        let (config, allowed, receipt) = (config.clone(), allowed.clone(), claim.receipt.clone());
        std::thread::spawn(move || {
            let acquired = Arc::new(AtomicBool::new(false));
            let observed = acquired.clone();
            test_sync::set_journal(move |locked| {
                if locked {
                    observed.store(true, Ordering::SeqCst);
                } else {
                    started_tx.send(()).unwrap();
                    continue_rx.recv().unwrap();
                }
            });
            submitted_if(&config, &receipt, || {
                assert!(
                    acquired.load(Ordering::SeqCst),
                    "policy callback ran before journal acquisition"
                );
                checked_tx.send(()).unwrap();
                allowed.load(Ordering::SeqCst)
            })
        })
    };
    started_rx.recv().unwrap();
    allowed.store(false, Ordering::SeqCst);
    drop(journal);
    continue_tx.send(()).unwrap();
    assert_eq!(
        job.join().unwrap().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    checked_rx.recv().unwrap();
    assert_eq!(std::fs::read(&claim.path).unwrap(), before);
    let record = read_record(
        &mut open_record(&claim.path, false).unwrap(),
        SESSION,
        &message_file(SESSION, MESSAGE),
    )
    .unwrap();
    assert_eq!(record.state, State::Claimed);
    assert_eq!(record.text.as_deref(), Some(TEXT));
}

#[test]
fn zero_write_deferral_preserves_exact_body_and_old_receipt_cannot_touch_the_retry() {
    for begun in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        let staged = stage(&config, MESSAGE, TEXT);
        let owner = consumer(&processes(), "one");
        let first = claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
            .unwrap()
            .unwrap();
        if begun {
            submitted(&config, &first.receipt).unwrap();
        }
        assert!(!staged.exists());
        defer_unsubmitted(&config, &first.receipt).unwrap();
        assert_eq!(std::fs::read_to_string(&staged).unwrap(), TEXT);
        assert!(!first.path.exists());
        assert!(pending_exact(&config, SESSION, MESSAGE).unwrap());
        let retry = claim_exact(&config, SESSION, MESSAGE, TEXT, &owner)
            .unwrap()
            .unwrap();
        assert_ne!(first.receipt.nonce, retry.receipt.nonce);
        assert_eq!(first.receipt.consumer, retry.receipt.consumer);
        let retained = std::fs::read(&retry.path).unwrap();
        assert!(submitted(&config, &first.receipt).is_err());
        assert!(defer_unsubmitted(&config, &first.receipt).is_err());
        assert!(in_doubt(&config, &first.receipt).is_err());
        assert!(delivered(&config, &first.receipt).is_err());
        assert!(undelivered(&config, &first.receipt).is_err());
        assert_eq!(std::fs::read(&retry.path).unwrap(), retained);
        submitted(&config, &retry.receipt).unwrap();
        delivered(&config, &retry.receipt).unwrap();
    }
}

#[test]
fn zero_write_deferral_never_requeues_settled_or_uncertain_receipts() {
    for outcome in [State::Delivered, State::Undelivered, State::InDoubt] {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        let staged = stage(&config, MESSAGE, TEXT);
        let claim = claim_exact(
            &config,
            SESSION,
            MESSAGE,
            TEXT,
            &consumer(&processes(), "one"),
        )
        .unwrap()
        .unwrap();
        submitted(&config, &claim.receipt).unwrap();
        transition(&config.inbox(), &claim.receipt, outcome).unwrap();
        let before = std::fs::read(&claim.path).unwrap();
        assert!(defer_unsubmitted(&config, &claim.receipt).is_err());
        assert_eq!(std::fs::read(&claim.path).unwrap(), before);
        assert!(!staged.exists());
        assert!(!pending_exact(&config, SESSION, MESSAGE).unwrap());
    }
}

#[test]
fn a_repeated_submission_still_requires_current_policy_without_rewriting_the_record() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "one"),
    )
    .unwrap()
    .unwrap();
    submitted(&config, &claim.receipt).unwrap();
    let before = std::fs::read(&claim.path).unwrap();
    let mut checked = false;
    let denied = submitted_if(&config, &claim.receipt, || {
        checked = true;
        false
    });
    assert!(
        checked,
        "an existing submission must not bypass the current policy check"
    );
    assert_eq!(denied.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read(&claim.path).unwrap(), before);
}

#[test]
fn a_nonce_source_failure_leaves_no_empty_claim_and_the_original_stage_can_retry() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let staged = stage(&config, MESSAGE, TEXT);
    test_sync::set_io_event(|event| {
        if event == "claim-nonce" {
            Err(io::Error::other("nonce source failed"))
        } else {
            Ok(())
        }
    });
    let failed = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "own"),
    );
    test_sync::set_io_event(|_| Ok(()));
    assert_eq!(failed.err().unwrap().to_string(), "nonce source failed");
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), TEXT);
    assert!(!config
        .inbox()
        .join(CLAIMED)
        .join(message_file(SESSION, MESSAGE))
        .exists());
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "retry"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(claim.receipt.nonce.len(), 36);
    assert_eq!(claim.text, TEXT);
}

#[test]
fn a_partial_rollback_temp_write_never_publishes_an_unreadable_final_fence() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "own"),
    )
    .unwrap()
    .unwrap();
    let _journal = journal_lock(&config.inbox(), true).unwrap();
    let record = read_record(
        &mut open_record(&claim.path, false).unwrap(),
        SESSION,
        &claim.receipt.file,
    )
    .unwrap();
    std::fs::remove_file(&claim.path).unwrap();
    let result = restore_claim_fence_using(
        &claim.path,
        &record,
        &config.inbox().join(CLAIMED),
        |file, _| {
            file.write_all(b"{\"")?;
            Err(io::Error::other("partial rollback write"))
        },
    );
    assert!(matches!(result, Err(RollbackFailure::Unpublished(_))));
    assert!(!claim.path.exists());
    assert_eq!(
        std::fs::read_dir(config.inbox().join(CLAIMED))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn atomic_rollback_publication_never_overwrites_a_foreign_final_path() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "own"),
    )
    .unwrap()
    .unwrap();
    let _journal = journal_lock(&config.inbox(), true).unwrap();
    let record = read_record(
        &mut open_record(&claim.path, false).unwrap(),
        SESSION,
        &claim.receipt.file,
    )
    .unwrap();
    std::fs::remove_file(&claim.path).unwrap();
    private_fs::write_private(&claim.path, b"foreign claim bytes").unwrap();
    let result = restore_claim_fence(&claim.path, &record, &config.inbox().join(CLAIMED));
    assert!(
        matches!(result, Err(RollbackFailure::Unpublished(ref error)) if error.kind() == io::ErrorKind::AlreadyExists)
    );
    assert_eq!(std::fs::read(&claim.path).unwrap(), b"foreign claim bytes");
    assert_eq!(
        std::fs::read_dir(config.inbox().join(CLAIMED))
            .unwrap()
            .count(),
        1
    );
}

// This test entry is invoked in its own process only by the parent below.
// Exit after the real hard-link publication skips every Rust destructor.
#[test]
fn rollback_orphan_crash_child() {
    let Some(home) = std::env::var_os("AGENT_RELAY_DEVIN_ROLLBACK_ORPHAN_TEST") else {
        return;
    };
    let config = config(Path::new(&home));
    let _journal = journal_lock(&config.inbox(), true).unwrap();
    let path = config
        .inbox()
        .join(CLAIMED)
        .join(message_file(SESSION, MESSAGE));
    let record = read_record(
        &mut open_record(&path, false).unwrap(),
        SESSION,
        &message_file(SESSION, MESSAGE),
    )
    .unwrap();
    std::fs::remove_file(&path).unwrap();
    test_sync::set_io_event(|event| {
        if event == "rollback-dir-sync" {
            std::process::exit(86);
        }
        Ok(())
    });
    let _ = restore_claim_fence(&path, &record, &config.inbox().join(CLAIMED));
    panic!("crash child did not reach post-hard-link publication");
}

#[test]
fn an_abrupt_post_publication_rollback_orphan_is_recovered_without_changing_the_final_receipt() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "own"),
    )
    .unwrap()
    .unwrap();
    let exact = std::fs::read(&claim.path).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "relay::devin::inbox::tests::rollback_orphan_crash_child",
            "--nocapture",
        ])
        .env("AGENT_RELAY_DEVIN_ROLLBACK_ORPHAN_TEST", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() >= Duration::from_secs(30) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("owned rollback crash-test child exceeded deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(86));
    let directory = config.inbox().join(CLAIMED);
    let orphans: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_str()
                .is_some_and(rollback_temporary_name)
        })
        .collect();
    assert_eq!(
        orphans.len(),
        1,
        "no-Drop process exit must leave an actual orphan"
    );
    assert!(same_file::is_same_file(&orphans[0], &claim.path).unwrap());
    assert_eq!(claim_count(&directory).unwrap(), 2);
    {
        let _route = route_lock(&config.inbox()).unwrap();
        assert!(capacity_locked(&config.inbox()).unwrap());
    }
    assert!(!orphans[0].exists());
    assert_eq!(claim_count(&directory).unwrap(), 1);
    assert_eq!(std::fs::read(&claim.path).unwrap(), exact);
    let retained = read_record(
        &mut open_record(&claim.path, false).unwrap(),
        SESSION,
        &claim.receipt.file,
    )
    .unwrap();
    assert_eq!(retained.receipt, claim.receipt);
    assert_eq!(retained.text.as_deref(), Some(TEXT));
}

#[test]
fn orphan_recovery_removes_only_reserved_private_regular_files() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "own"),
    )
    .unwrap()
    .unwrap();
    let exact = std::fs::read(&claim.path).unwrap();
    let directory = config.inbox().join(CLAIMED);
    let ours = directory.join(format!(
        "{ROLLBACK_TEMP_PREFIX}abcdefghijklmnop{ROLLBACK_TEMP_SUFFIX}"
    ));
    private_fs::write_private(&ours, b"partial abandoned rollback body").unwrap();
    let foreign = directory.join("foreign-rollback.tmp");
    private_fs::write_private(&foreign, b"foreign file").unwrap();
    let malformed = directory.join(format!("{ROLLBACK_TEMP_PREFIX}short{ROLLBACK_TEMP_SUFFIX}"));
    private_fs::write_private(&malformed, b"not our reserved pattern").unwrap();
    let folder = directory.join(format!(
        "{ROLLBACK_TEMP_PREFIX}qrstuvwxyzABCDEF{ROLLBACK_TEMP_SUFFIX}"
    ));
    std::fs::create_dir(&folder).unwrap();
    #[cfg(unix)]
    let (link, target) = {
        let link = directory.join(format!(
            "{ROLLBACK_TEMP_PREFIX}GHIJKLMNOPQRSTUV{ROLLBACK_TEMP_SUFFIX}"
        ));
        let target = home.path().join("foreign-target");
        private_fs::write_private(&target, b"do not delete through symlink").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        (link, target)
    };
    {
        let _route = route_lock(&config.inbox()).unwrap();
        assert!(capacity_locked(&config.inbox()).unwrap());
    }
    assert!(!ours.exists());
    assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign file");
    assert!(malformed.exists());
    assert!(folder.is_dir());
    #[cfg(unix)]
    {
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read(target).unwrap(),
            b"do not delete through symlink"
        );
    }
    assert_eq!(std::fs::read(&claim.path).unwrap(), exact);
}

#[cfg(unix)]
#[test]
fn an_orphan_unlink_permission_error_keeps_it_counted_without_blocking_free_capacity() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    stage(&config, MESSAGE, TEXT);
    let directory = config.inbox().join(CLAIMED);
    private_dir(&directory).unwrap();
    let orphan = directory.join(format!(
        "{ROLLBACK_TEMP_PREFIX}abcdefghijklmnop{ROLLBACK_TEMP_SUFFIX}"
    ));
    private_fs::write_private(&orphan, b"abandoned temporary").unwrap();
    test_sync::set_io_event(|event| {
        if event == "rollback_orphan_remove" {
            Err(io::Error::from_raw_os_error(libc::EACCES))
        } else {
            Ok(())
        }
    });
    {
        let _journal = route_lock(&config.inbox()).unwrap();
        assert!(capacity_locked(&config.inbox()).unwrap());
        assert!(capacity_outcome(&config.inbox()).is_none());
    }
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "one"),
    )
    .unwrap()
    .unwrap();
    assert!(orphan.exists());
    assert_eq!(claim.text, TEXT);
    // The orphan still consumes one slot alongside the live claim. Unknown
    // entries count too; none may be evicted to manufacture free capacity.
    for index in 0..MAX_CLAIMS - 2 {
        private_fs::write_private(&directory.join(format!("foreign-{index}")), b"foreign").unwrap();
    }
    {
        let _journal = route_lock(&config.inbox()).unwrap();
        assert_eq!(claim_count(&directory).unwrap(), MAX_CLAIMS);
        assert!(!capacity_locked(&config.inbox()).unwrap());
        assert!(matches!(
            capacity_outcome(&config.inbox()),
            Some(InjectOutcome::Waiting(_))
        ));
    }
    test_sync::set_io_event(|_| Ok(()));
    assert!(orphan.exists());
    assert!(claim.path.exists());
}

fn veto_with_cleanup_failure(
    event: &'static str,
) -> (tempfile::TempDir, DevinConfig, Claim, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let staged = stage(&config, MESSAGE, TEXT);
    let claim = claim_exact(
        &config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "one"),
    )
    .unwrap()
    .unwrap();
    test_sync::set_io_event(move |at| {
        if at == event {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected terminal cleanup EACCES",
            ))
        } else {
            Ok(())
        }
    });
    let error = defer_origin_if(&config, &claim.receipt, |_| false).unwrap_err();
    test_sync::set_io_event(|_| Ok(()));
    assert!(matches!(error.phase, DeferralPhase::TerminalCleanup));
    assert!(error.to_string().contains("terminal claim remains fenced"));
    let record = read_record(
        &mut open_record(&claim.path, false).unwrap(),
        SESSION,
        &message_file(SESSION, MESSAGE),
    )
    .unwrap();
    assert_eq!(record.state, State::Undelivered);
    assert_eq!(record.receipt, claim.receipt);
    assert!(record.text.is_none());
    (home, config, claim, staged)
}
fn age_receipt(path: &Path) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - TOMBSTONE_FOR - Duration::from_secs(1))
        .unwrap();
}
#[test]
fn vetoed_stage_cleanup_is_terminal_and_retries_on_ordinary_capacity_before_tombstone_age() {
    let (_home, config, claim, staged) = veto_with_cleanup_failure("terminal_stage_remove");
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), TEXT);
    assert!(claim.path.exists());
    assert!(!pending_exact(&config, SESSION, MESSAGE).unwrap());
    assert!(defer_unsubmitted(&config, &claim.receipt).is_err());
    assert!(matches!(
        observe_claim(&config, &processes(), SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Refused(_))
    ));
    {
        let _journal = route_lock(&config.inbox()).unwrap();
        assert!(capacity_locked(&config.inbox()).unwrap());
    }
    assert!(
        !staged.exists(),
        "ordinary young-record recovery must retry exact terminal bytes"
    );
    assert!(
        claim.path.exists(),
        "the replay-horizon fence stays after successful cleanup"
    );
    assert!(claim_in(
        &config.inbox(),
        SESSION,
        &Consumer::Hook {
            process: processes().process(40).unwrap().into()
        },
        1
    )
    .unwrap()
    .is_empty());
    age_receipt(&claim.path);
    {
        let _journal = route_lock(&config.inbox()).unwrap();
        assert!(capacity_locked(&config.inbox()).unwrap());
    }
    assert!(!claim.path.exists());
}
#[test]
fn terminal_fence_cannot_retire_until_stage_directory_removal_is_durable() {
    let (_home, config, claim, staged) = veto_with_cleanup_failure("terminal_stage_sync");
    assert!(
        !staged.exists(),
        "unlink precedes the injected sync failure"
    );
    age_receipt(&claim.path);
    test_sync::set_io_event(|event| {
        if event == "terminal_stage_sync" {
            Err(io::Error::other("inbox directory sync unavailable"))
        } else {
            Ok(())
        }
    });
    {
        let _journal = route_lock(&config.inbox()).unwrap();
        assert!(capacity_locked(&config.inbox()).unwrap());
        assert_eq!(claim_count(&config.inbox().join(CLAIMED)).unwrap(), 1);
    }
    assert!(
        claim.path.exists(),
        "an absent but unconfirmed stage must remain fenced"
    );
    test_sync::set_io_event(|_| Ok(()));
    {
        let _journal = route_lock(&config.inbox()).unwrap();
        assert!(capacity_locked(&config.inbox()).unwrap());
    }
    assert!(!claim.path.exists());
}
#[test]
fn ordinary_terminal_recovery_preserves_different_message_bytes() {
    let (_home, config, claim, staged) = veto_with_cleanup_failure("terminal_stage_remove");
    private_fs::write_private(&staged, b"different body").unwrap();
    let other = stage(&config, "another-message", TEXT);
    age_receipt(&claim.path);
    {
        let _journal = route_lock(&config.inbox()).unwrap();
        assert!(capacity_locked(&config.inbox()).unwrap());
    }
    assert_eq!(std::fs::read(&staged).unwrap(), b"different body");
    assert_eq!(std::fs::read_to_string(other).unwrap(), TEXT);
    assert!(claim.path.exists());
}
#[cfg(unix)]
#[test]
fn ordinary_terminal_recovery_never_deletes_symlink_or_nonprivate_stage_objects() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    for link in [false, true] {
        let (home, config, claim, staged) = veto_with_cleanup_failure("terminal_stage_remove");
        let target = home.path().join("unrelated-target");
        private_fs::write_private(&target, TEXT.as_bytes()).unwrap();
        if link {
            std::fs::remove_file(&staged).unwrap();
            symlink(&target, &staged).unwrap();
        } else {
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        age_receipt(&claim.path);
        {
            let _journal = route_lock(&config.inbox()).unwrap();
            assert!(capacity_locked(&config.inbox()).unwrap());
        }
        assert!(claim.path.exists());
        assert!(std::fs::symlink_metadata(&staged).is_ok());
        assert_eq!(std::fs::read_to_string(target).unwrap(), TEXT);
    }
}
#[test]
fn ordinary_terminal_recovery_never_cleans_uncertain_or_invalid_receipts() {
    for invalid_record in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        stage(&config, MESSAGE, TEXT);
        let claim = claim_exact(
            &config,
            SESSION,
            MESSAGE,
            TEXT,
            &consumer(&processes(), "one"),
        )
        .unwrap()
        .unwrap();
        if invalid_record {
            private_fs::write_private(&claim.path, b"unreadable receipt").unwrap();
        } else {
            in_doubt(&config, &claim.receipt).unwrap();
        }
        let staged = stage(&config, MESSAGE, TEXT);
        age_receipt(&claim.path);
        {
            let _journal = route_lock(&config.inbox()).unwrap();
            assert!(capacity_locked(&config.inbox()).unwrap());
        }
        assert!(claim.path.exists());
        assert_eq!(std::fs::read_to_string(staged).unwrap(), TEXT);
    }
}

#[path = "batched_cleanup_tests.rs"]
mod batched_cleanup_tests;

#[path = "writer_audit_tests.rs"]
mod writer_audit_tests;
