//! Owned test worker with positive readiness and bounded failure cleanup.
use super::*;
use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
const WAIT: Duration = Duration::from_secs(10);
pub(super) enum Boundary {
    Journal,
    #[cfg(unix)]
    ClaimResult,
}
pub(super) struct ClaimWorker {
    ready: mpsc::Receiver<()>,
    release: Option<mpsc::Sender<()>>,
    handle: Option<thread::JoinHandle<std::io::Result<Option<inbox::Claim>>>>,
}
impl ClaimWorker {
    pub(super) fn spawn(
        core: std::sync::Arc<Core>,
        registration: Registration,
        text: String,
        consumer: inbox::Consumer,
        boundary: Boundary,
    ) -> Self {
        let (waiting, ready) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        // The only sender moves into the actual worker. An early return
        // drops it (including its thread-local hook), disconnecting readiness.
        let handle = thread::spawn(move || {
            match boundary {
                Boundary::Journal => {
                    let mut first = true;
                    inbox::test_sync::set_journal(move |acquired| {
                        if !acquired && first {
                            first = false;
                            let _ = waiting.send(());
                            resume
                                .recv_timeout(WAIT)
                                .expect("the owner releases or drops the worker within WAIT");
                        }
                    });
                }
                #[cfg(unix)]
                Boundary::ClaimResult => inbox::test_sync::set_io_event(move |event| {
                    if event == "claim-result" {
                        let _ = waiting.send(());
                        resume
                            .recv_timeout(WAIT)
                            .expect("the owner releases or drops the worker within WAIT");
                    }
                    Ok(())
                }),
            }
            core.claim_devin_offer_if(
                &registration,
                "delivery-one",
                "one",
                &text,
                &consumer,
                || true,
            )
        });
        Self {
            ready,
            release: Some(release),
            handle: Some(handle),
        }
    }
    pub(super) fn wait_ready(&self) -> Result<(), mpsc::RecvTimeoutError> {
        self.ready.recv_timeout(WAIT)
    }
    pub(super) fn finish(mut self) -> std::io::Result<Option<inbox::Claim>> {
        self.release();
        let handle = self
            .handle
            .take()
            .expect("spawn sets the handle and only this consuming call takes it");
        let deadline = Instant::now() + WAIT;
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        // Never turn a failed readiness bound into an unbounded join.
        assert!(
            handle.is_finished(),
            "owned claim worker did not finish after release"
        );
        handle.join().expect("the owned claim worker panicked")
    }
    fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}
impl Drop for ClaimWorker {
    fn drop(&mut self) {
        self.release();
        if let Some(handle) = self.handle.take_if(|handle| handle.is_finished()) {
            let _ = handle.join();
        }
        // An unfinished worker is detached after its release signal rather
        // than hanging the test process in an unconditional join.
    }
}

#[test]
fn an_early_claim_exit_disconnects_readiness_and_the_owned_worker_is_joined() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "original body");
    let worker = ClaimWorker::spawn(
        core,
        r,
        "mismatching body".into(),
        test_consumer("own"),
        Boundary::Journal,
    );
    assert_eq!(
        worker.wait_ready(),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(worker.finish().unwrap().is_none());
}

fn assert_drop_before_boundary_does_not_panic(boundary: Boundary) {
    let root = tempfile::tempdir().expect("the system temp folder is writable");
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "original body");
    // reserve_origin takes this mutex before either actual boundary. Holding
    // it guarantees owner cancellation precedes notification, independently
    // of whether the new thread has started running yet.
    let blocked = core.delivery.lock().expect("no worker holds it yet");
    let mut worker = ClaimWorker::spawn(
        core.clone(),
        r,
        "original body".into(),
        test_consumer("own"),
        boundary,
    );
    let owned = worker.handle.take().expect("spawn just set the handle");
    drop(worker); // Drops readiness receiver and queues the release signal.
    drop(blocked);
    let deadline = Instant::now() + WAIT;
    while !owned.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
    assert!(owned.is_finished(), "cancelled owned worker did not finish");
    let claim = owned
        .join()
        .expect("owner cancellation must not panic the worker")
        .expect("the claim's files in the temp folder are usable")
        .expect("the offer's own body is claimable");
    assert_eq!(
        claim.text, "original body",
        "the claim must carry the offered body"
    );
}

#[test]
fn dropping_the_owner_before_the_journal_boundary_does_not_panic_the_worker() {
    assert_drop_before_boundary_does_not_panic(Boundary::Journal);
}

#[cfg(unix)]
#[test]
fn dropping_the_owner_before_the_claim_result_boundary_does_not_panic_the_worker() {
    assert_drop_before_boundary_does_not_panic(Boundary::ClaimResult);
}
