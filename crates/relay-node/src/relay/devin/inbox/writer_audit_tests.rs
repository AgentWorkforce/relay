//! Assert the real journal lock at the verification/publication boundary.
use super::*;
use std::{cell::RefCell, rc::Rc, sync::mpsc, time::Instant};

#[test]
fn a_conforming_writer_cannot_lock_the_journal_between_terminal_verify_and_persist() {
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
    let journal_path = config.inbox().join(".claim.lock");
    let claim_path = claim.path.clone();
    let worker = Rc::new(RefCell::new(None));
    let pending = worker.clone();
    test_sync::set_io_event(move |event| {
        if event != "veto-after-verify" {
            return Ok(());
        }
        let (journal_path, claim_path) = (journal_path.clone(), claim_path.clone());
        let (contention_tx, contention_rx) = mpsc::sync_channel(0);
        let task = std::thread::spawn(move || {
            // Separate open file description: this is the same .claim.lock
            // every conforming claim/transition/defer/prune writer acquires.
            let journal = OpenOptions::new()
                .read(true)
                .write(true)
                .open(journal_path)
                .unwrap();
            let error = journal
                .try_lock_exclusive()
                .expect_err("publication owner must still hold the actual journal");
            let expected = fs2::lock_contended_error();
            assert_eq!(error.raw_os_error(), expected.raw_os_error());
            assert_eq!(error.kind(), expected.kind());
            #[cfg(unix)]
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            contention_tx.send(()).unwrap();
            journal.lock_exclusive().unwrap();
            // A later conforming writer sees the new fence after the owner
            // releases the transaction; it never observes a replacement gap.
            read_record(
                &mut open_record(&claim_path, false).unwrap(),
                SESSION,
                &message_file(SESSION, MESSAGE),
            )
            .unwrap()
        });
        *pending.borrow_mut() = Some(task);
        // A positive kernel contention result, not an elapsed-time guess,
        // must arrive before the owner proceeds to its actual atomic persist.
        contention_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("journal contender must report its positive kernel result");
        Ok(())
    });
    let error = defer_origin_if(&config, &claim.receipt, |_| false).unwrap_err();
    test_sync::set_io_event(|_| Ok(()));
    let worker = worker.borrow_mut().take().unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !worker.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        worker.is_finished(),
        "journal contender must finish after transaction release"
    );
    let record = worker.join().unwrap();
    assert!(matches!(error.phase, DeferralPhase::Removed));
    assert_eq!(record.receipt, claim.receipt);
    assert_eq!(record.state, State::Undelivered);
    assert!(record.text.is_none());
    assert!(!config.inbox().join(message_file(SESSION, MESSAGE)).exists());
}
