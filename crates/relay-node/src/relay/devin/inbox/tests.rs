use super::*;
use crate::relay::process::{FakeProcess, FakeProcesses};
use std::sync::{Arc, Barrier};

const SESSION: &str = "native-test";
const MESSAGE: &str = "message-1";
const TEXT: &str = "[via Agent Relay] harmless test";

fn config(home: &Path) -> DevinConfig {
    DevinConfig::from_env(&|_| None, home)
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
    let mut record = open_record(&claim.path, false)
        .and_then(|mut f| read_record(&mut f, SESSION, &message_file(SESSION, MESSAGE)))
        .unwrap();
    record.claimed_at_ms = 1;
    std::fs::write(&claim.path, serde_json::to_vec(&record).unwrap()).unwrap();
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
    let mut record = open_record(&claim.path, false)
        .and_then(|mut f| read_record(&mut f, SESSION, &message_file(SESSION, MESSAGE)))
        .unwrap();
    record.claimed_at_ms = 1;
    std::fs::write(&claim.path, serde_json::to_vec(&record).unwrap()).unwrap();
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
