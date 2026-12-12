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
                            resume.recv_timeout(WAIT).unwrap();
                        }
                    });
                }
                #[cfg(unix)]
                Boundary::ClaimResult => inbox::test_sync::set_io_event(move |event| {
                    if event == "claim-result" {
                        let _ = waiting.send(());
                        resume.recv_timeout(WAIT).unwrap();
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
        let deadline = Instant::now() + WAIT;
        while !self.handle.as_ref().unwrap().is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        // Never turn a failed readiness bound into an unbounded join.
        assert!(
            self.handle.as_ref().unwrap().is_finished(),
            "owned claim worker did not finish after release"
        );
        self.handle.take().unwrap().join().unwrap()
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
        if self
            .handle
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            let _ = self.handle.take().unwrap().join();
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
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "original body");
    // reserve_origin takes this mutex before either actual boundary. Holding
    // it guarantees owner cancellation precedes notification, independently
    // of whether the new thread has started running yet.
    let blocked = core.delivery.lock().unwrap();
    let mut worker = ClaimWorker::spawn(
        core.clone(),
        r,
        "original body".into(),
        test_consumer("own"),
        boundary,
    );
    let owned = worker.handle.take().unwrap();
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
        .unwrap()
        .unwrap();
    assert_eq!(claim.text, "original body");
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
