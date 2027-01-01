use super::*;
use std::{cell::Cell, rc::Rc};

fn terminal_rows(
    config: &DevinConfig,
    prefix: &str,
    count: usize,
    old: bool,
    staged: bool,
) -> Vec<PathBuf> {
    let inbox = config.inbox();
    private_dir(&inbox).unwrap();
    let directory = inbox.join(CLAIMED);
    private_dir(&directory).unwrap();
    let owner = consumer(&processes(), "one");
    (0..count)
        .map(|index| {
            let name = message_file(SESSION, &format!("{prefix}-{index}"));
            let receipt = Receipt {
                nonce: claim_nonce().unwrap(),
                session: SESSION.into(),
                file: name.clone(),
                digest: hash(TEXT),
                consumer: owner.clone(),
            };
            let record = Record {
                version: 2,
                claimed_tick_ms: monotonic_ms().unwrap(),
                receipt,
                body_digest: body_digest(TEXT),
                state: State::Undelivered,
                text: None,
            };
            let path = directory.join(&name);
            private_fs::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
            if staged {
                private_fs::write_private(&inbox.join(&name), TEXT.as_bytes()).unwrap();
            }
            if old {
                age_receipt(&path);
            }
            path
        })
        .collect()
}
fn capacity(config: &DevinConfig) {
    let _journal = route_lock(&config.inbox()).unwrap();
    assert!(capacity_locked(&config.inbox()).unwrap());
}
#[test]
fn over_a_thousand_young_absent_terminal_stages_need_no_inbox_sync() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let paths = terminal_rows(&config, "young", 1100, false, false);
    let syncs = Rc::new(Cell::new(0));
    let observed = syncs.clone();
    test_sync::set_io_event(move |event| {
        if event == "terminal_stage_sync" {
            observed.set(observed.get() + 1);
        }
        Ok(())
    });
    capacity(&config);
    test_sync::set_io_event(|_| Ok(()));
    assert_eq!(syncs.get(), 0);
    assert!(paths.iter().all(|path| path.exists()));
}
#[test]
fn matching_removals_and_aged_candidates_share_one_sync_before_any_fence_retirement() {
    for old in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        let mut paths = terminal_rows(&config, "matching", 32, old, true);
        paths.extend(terminal_rows(&config, "absent", 32, old, false));
        let syncs = Rc::new(Cell::new(0));
        let observed = syncs.clone();
        let before = paths.clone();
        test_sync::set_io_event(move |event| {
            if event == "terminal_stage_sync" {
                assert!(
                    before.iter().all(|path| path.exists()),
                    "no candidate fence may retire before the batch sync"
                );
                observed.set(observed.get() + 1);
            }
            Ok(())
        });
        capacity(&config);
        test_sync::set_io_event(|_| Ok(()));
        assert_eq!(syncs.get(), 1);
        assert!(paths.iter().all(|path| path.exists() != old));
        for path in paths {
            assert!(!config.inbox().join(path.file_name().unwrap()).exists());
        }
    }
}
#[test]
fn a_failed_batch_sync_preserves_every_candidate_fence_until_a_later_successful_pass() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let mut paths = terminal_rows(&config, "matching", 24, true, true);
    paths.extend(terminal_rows(&config, "absent", 24, true, false));
    let syncs = Rc::new(Cell::new(0));
    let observed = syncs.clone();
    test_sync::set_io_event(move |event| {
        if event == "terminal_stage_sync" {
            observed.set(observed.get() + 1);
            return Err(io::Error::other("batch sync failed"));
        }
        Ok(())
    });
    capacity(&config);
    assert_eq!(syncs.get(), 1);
    assert!(paths.iter().all(|path| path.exists()));
    let observed = syncs.clone();
    test_sync::set_io_event(move |event| {
        if event == "terminal_stage_sync" {
            observed.set(observed.get() + 1);
        }
        Ok(())
    });
    capacity(&config);
    test_sync::set_io_event(|_| Ok(()));
    assert_eq!(
        syncs.get(),
        2,
        "one additional sync confirms all prior absences"
    );
    assert!(paths.iter().all(|path| !path.exists()));
}

fn original_claim(config: &DevinConfig) -> Claim {
    stage(config, MESSAGE, TEXT);
    claim_exact(
        config,
        SESSION,
        MESSAGE,
        TEXT,
        &consumer(&processes(), "one"),
    )
    .unwrap()
    .unwrap()
}
#[test]
fn an_actual_partial_terminal_temp_write_never_truncates_the_original_claim() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let claim = original_claim(&config);
    let original = std::fs::read(&claim.path).unwrap();
    let _journal = route_lock(&config.inbox()).unwrap();
    let mut held = open_record(&claim.path, true).unwrap();
    held.lock_exclusive().unwrap();
    let record = read_record(&mut held, SESSION, &message_file(SESSION, MESSAGE)).unwrap();
    let result = terminal_publish::publish_using(
        &claim.path,
        &held,
        &record,
        &config.inbox().join(CLAIMED),
        |file, terminal| {
            let encoded = serde_json::to_vec(terminal).unwrap();
            let half = encoded.len() / 2;
            std::io::Write::write_all(file, &encoded[..half])?;
            file.sync_all()?;
            assert_eq!(file.metadata()?.len(), half as u64);
            assert!(private_fs::private_to_owner(&file.metadata()?, 0o077));
            assert!(std::fs::read_dir(config.inbox().join(CLAIMED))?
                .filter_map(Result::ok)
                .any(|entry| entry
                    .file_name()
                    .to_str()
                    .is_some_and(rollback_temporary_name)));
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "actual partial temporary write",
            ))
        },
    );
    assert!(matches!(
        result.unwrap_err().phase,
        DeferralPhase::BeforeUnlink
    ));
    assert_eq!(std::fs::read(&claim.path).unwrap(), original);
    let readable = read_record(
        &mut open_record(&claim.path, false).unwrap(),
        SESSION,
        &message_file(SESSION, MESSAGE),
    )
    .unwrap();
    assert_eq!(readable.receipt, claim.receipt);
    assert_eq!(readable.text.as_deref(), Some(TEXT));
}
#[test]
fn terminal_temp_sync_failure_preserves_the_complete_original_receipt() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let claim = original_claim(&config);
    let original = std::fs::read(&claim.path).unwrap();
    test_sync::set_io_event(|event| {
        if event == "veto-temp-sync" {
            Err(io::Error::other("temporary sync failed"))
        } else {
            Ok(())
        }
    });
    let error = defer_origin_if(&config, &claim.receipt, |_| false).unwrap_err();
    test_sync::set_io_event(|_| Ok(()));
    assert!(matches!(error.phase, DeferralPhase::BeforeUnlink));
    assert_eq!(std::fs::read(&claim.path).unwrap(), original);
    assert!(matches!(
        observe_claim(&config, &processes(), SESSION, MESSAGE, TEXT),
        Some(InjectOutcome::Accepted(_))
    ));
}
#[test]
fn terminal_directory_sync_failure_keeps_a_complete_new_terminal_fence_for_cleanup() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let claim = original_claim(&config);
    test_sync::set_io_event(|event| {
        if event == "veto-dir-sync" {
            Err(io::Error::other("published directory sync failed"))
        } else {
            Ok(())
        }
    });
    let error = defer_origin_if(&config, &claim.receipt, |_| false).unwrap_err();
    test_sync::set_io_event(|_| Ok(()));
    assert!(matches!(error.phase, DeferralPhase::TerminalCleanup));
    let record = read_record(
        &mut open_record(&claim.path, false).unwrap(),
        SESSION,
        &message_file(SESSION, MESSAGE),
    )
    .unwrap();
    assert_eq!(record.state, State::Undelivered);
    assert_eq!(record.receipt, claim.receipt);
    assert!(record.text.is_none());
    let staged = config.inbox().join(message_file(SESSION, MESSAGE));
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), TEXT);
    capacity(&config);
    assert!(claim.path.exists());
    assert!(!staged.exists());
}
#[test]
fn terminal_publication_never_overwrites_a_replaced_foreign_claim_even_with_identical_bytes() {
    let home = tempfile::tempdir().unwrap();
    let config = config(home.path());
    let claim = original_claim(&config);
    let original = std::fs::read(&claim.path).unwrap();
    let _journal = route_lock(&config.inbox()).unwrap();
    let mut held = open_record(&claim.path, true).unwrap();
    held.lock_exclusive().unwrap();
    let record = read_record(&mut held, SESSION, &message_file(SESSION, MESSAGE)).unwrap();
    let saved = home.path().join("original-claimed-object");
    let result = terminal_publish::publish_using(
        &claim.path,
        &held,
        &record,
        &config.inbox().join(CLAIMED),
        |file, terminal| {
            serde_json::to_writer(file, terminal).unwrap();
            std::fs::rename(&claim.path, &saved)?;
            private_fs::write_private(&claim.path, &original).map_err(io::Error::other)
        },
    );
    assert!(matches!(
        result.unwrap_err().phase,
        DeferralPhase::BeforeUnlink
    ));
    assert_eq!(std::fs::read(&claim.path).unwrap(), original);
    assert_eq!(std::fs::read(saved).unwrap(), original);
}
