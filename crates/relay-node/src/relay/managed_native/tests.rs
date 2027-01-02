use super::*;
use crate::relay::process::{FakeProcess, FakeProcesses};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

pub(crate) const SID: &str = "c0a1b2c3-0000-4000-8000-012345678901";
thread_local! {
    static FAIL_SAVE: std::cell::RefCell<Option<(PathBuf, usize)>> = const { std::cell::RefCell::new(None) };
}
pub(super) fn save_fault(path: &Path) -> io::Result<()> {
    FAIL_SAVE.with(|fault| {
        let mut fault = fault.borrow_mut();
        if let Some((target, left)) = fault.as_mut() {
            if target == path && *left > 0 {
                *left -= 1;
                return Err(io::ErrorKind::Other.into());
            }
        }
        Ok(())
    })
}
/// A real FIFO and an echo-only child, never a model or live account.
pub(crate) struct World {
    _home: tempfile::TempDir,
    pub(crate) root: PathBuf,
    paths: Paths,
    descriptor: Descriptor,
    receipt_wait: Duration,
    pub(crate) frames: Arc<Mutex<Vec<Value>>>,
    invalid: Arc<AtomicUsize>,
    table: Arc<FakeProcesses>,
    stop: Arc<AtomicBool>,
    child: Child,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl World {
    pub(crate) fn new(ack: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(home.path()).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let paths = Paths {
            home: root.clone(),
            registry: root.join("state/agent-relay/native-headless"),
            journal: root.join("core-journal"),
        };
        fs::create_private_dir_all(&paths.registry).unwrap();
        let instance_id = crate::relay::store::random_uuid();
        let directory = root.join("runtime").join(&instance_id);
        let receipts = root.join("receipts");
        fs::create_private_dir_all(&directory).unwrap();
        fs::create_private_dir_all(&receipts).unwrap();
        let fifo = channel::input_path(&directory, SID);
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        fs::write_atomic(
            &channel::log_path(&directory, SID),
            format!("{}\n", json!({"type":"result","session_id":SID})).as_bytes(),
        )
        .unwrap();
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let descriptor = Descriptor {
            version: 1,
            kind: "claude".into(),
            session_id: SID.into(),
            instance_id,
            runtime_pid: std::process::id() as i32,
            child_pid: child.id() as i32,
            directory,
            receipts,
        };
        fs::write_atomic(
            &paths.descriptor(SID),
            &serde_json::to_vec(&descriptor).unwrap(),
        )
        .unwrap();
        let table = Arc::new(FakeProcesses::default());
        let system = SystemProcesses::default();
        for pid in [descriptor.runtime_pid, descriptor.child_pid] {
            let p = system.process(pid).unwrap();
            table.insert(
                pid,
                FakeProcess {
                    parent: p.parent,
                    uid: p.uid,
                    start: p.start,
                    ..Default::default()
                },
            );
        }
        let frames = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&fifo)
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (saved, finished, bad, d) = (
            frames.clone(),
            stop.clone(),
            invalid.clone(),
            descriptor.clone(),
        );
        let thread = std::thread::spawn(move || {
            let mut pending = Vec::new();
            let mut buffer = [0u8; 4096];
            while !finished.load(Ordering::SeqCst) {
                match reader.read(&mut buffer) {
                    Ok(n) if n > 0 => {
                        pending.extend_from_slice(&buffer[..n]);
                        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                            let line: Vec<_> = pending.drain(..=end).collect();
                            let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
                                if line.iter().any(|b| !b.is_ascii_whitespace()) {
                                    bad.fetch_add(1, Ordering::SeqCst);
                                }
                                continue;
                            };
                            let Some(uuid) = frame["uuid"].as_str() else {
                                continue;
                            };
                            let Some(text) = frame["message"]["content"].as_str() else {
                                continue;
                            };
                            let digest = hash(format!("{SID}\0{uuid}\0{text}"));
                            let path = d.receipts.join(format!("{uuid}.json"));
                            let mut receipt = json!({"version":1,"session_id":SID,"uuid":uuid,"digest":digest,
                                "instance_id":d.instance_id,"state":"in_doubt"});
                            fs::write_atomic(&path, &serde_json::to_vec(&receipt).unwrap())
                                .unwrap();
                            stdin.write_all(&line).unwrap();
                            stdin.flush().unwrap();
                            let mut echoed = String::new();
                            if stdout.read_line(&mut echoed).unwrap_or(0) == 0 {
                                return;
                            }
                            saved
                                .lock()
                                .unwrap()
                                .push(serde_json::from_str(&echoed).unwrap());
                            if ack {
                                receipt["state"] = json!("accepted");
                                fs::write_atomic(&path, &serde_json::to_vec(&receipt).unwrap())
                                    .unwrap();
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    _ => {}
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            _home: home,
            root,
            paths,
            descriptor,
            // Acknowledging fixtures make two durable writes; keep intentional timeouts short.
            receipt_wait: if ack {
                RECEIPT_WAIT
            } else {
                Duration::from_millis(100)
            },
            frames,
            invalid,
            table,
            stop,
            child,
            thread: Some(thread),
        }
    }
    pub(crate) fn state_home(&self) -> PathBuf {
        self.root.join("state")
    }
    pub(crate) fn stale_descriptor(&self) {
        let mut descriptor = self.descriptor.clone();
        descriptor.directory = self.root.join("gone");
        fs::write_atomic(
            &self.paths.descriptor(SID),
            &serde_json::to_vec(&descriptor).unwrap(),
        )
        .unwrap();
    }
    pub(crate) fn remove_receipt_and_descriptor(&self, message_id: &str) {
        let uuid = MessageRef::native_uuid(&MessageRef::of(message_id));
        std::fs::remove_file(self.descriptor.receipts.join(format!("{uuid}.json"))).unwrap();
        std::fs::remove_file(self.paths.descriptor(SID)).unwrap();
    }
    pub(crate) fn unattempted_record(
        &self,
        core: &Core,
        r: &Registration,
        d: &Delivery,
        text: &str,
    ) {
        let input = Input::new(r, d, text);
        let paths = Paths::new(core);
        let record = Record {
            version: 1,
            binding: input.binding.clone(),
            uuid: input.uuid.clone(),
            digest: input.digest.clone(),
            descriptor: self.descriptor.clone(),
            attempted: false,
        };
        save(
            &paths,
            &paths.shared(&input).join(format!("{}.json", input.uuid)),
            &record,
        )
        .unwrap();
    }
    pub(crate) fn hold_session_lock(
        &self,
        core: &Core,
        r: &Registration,
        d: &Delivery,
    ) -> std::fs::File {
        let input = Input::new(r, d, "unused");
        let directory = Paths::new(core).shared(&input);
        durable_dirs(&directory, &core.config.home).unwrap();
        fs::lock_exclusive(&directory.join(".lock")).unwrap()
    }
    fn input(&self, id: &str, text: &str) -> Input {
        let r: Registration = serde_json::from_value(json!({"name":"worker","agentID":"recipient",
            "target":{"kind":"claude-terminal","id":SID},"baseURL":"https://relay.test",
            "registeredAt":"2026-12-06T00:00:00Z"}))
        .unwrap();
        let d = Delivery {
            id: id.into(),
            message_id: format!("message-{id}"),
            sender_id: Some("owner".into()),
            text: Some(text.into()),
            ..Default::default()
        };
        Input::new(&r, &d, text)
    }
    fn outcome(&self, input: &Input, admit: Option<&(dyn NativeAdmission + Send + Sync)>) -> Offer {
        offer(&self.paths, input, &*self.table, admit, self.receipt_wait)
    }
    fn wait_for_frame(&self) {
        // An intentional timeout can fire before the fixture records the frame and its receipt.
        let deadline = Instant::now() + RECEIPT_WAIT;
        while self.frames.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < deadline,
                "fixture did not record the frame"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for World {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn outcome(offer: Offer) -> InjectOutcome {
    match offer {
        Offer::Outcome(o) => o,
        o => panic!("{o:?}"),
    }
}

#[test]
fn exact_user_body_reaches_real_child_once_and_prior_receipt_needs_no_new_admission() {
    let w = World::new(true);
    let input = w.input("one", "plain owner input λ\nwith attachments");
    assert_eq!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::Delivered
    );
    assert_eq!(
        outcome(w.outcome(&input, Some(&|| false))),
        InjectOutcome::Delivered
    );
    assert_eq!(outcome(w.outcome(&input, None)), InjectOutcome::Delivered);
    let frames = w.frames.lock().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "user");
    assert_eq!(frames[0]["message"]["role"], "user");
    assert_eq!(frames[0]["message"]["content"], input.text);
    assert_eq!(frames[0]["uuid"], input.uuid);
    assert_eq!(frames[0].as_object().unwrap().len(), 3);
}

#[test]
fn interrupted_frame_is_discarded_by_newline_and_uncertain_command_is_not_replayed() {
    let w = World::new(true);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(channel::input_path(&w.descriptor.directory, SID))
        .unwrap();
    file.write_all(br#"{"type":"user","uuid":"interrupted"#)
        .unwrap();
    let input = w.input("fresh", "fresh input");
    assert_eq!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::Delivered
    );
    assert_eq!(w.invalid.load(Ordering::SeqCst), 1);
    assert_eq!(w.frames.lock().unwrap().len(), 1);
    assert_eq!(
        w.frames.lock().unwrap()[0]["message"]["content"],
        "fresh input"
    );
}

#[test]
fn timeout_is_nonreplayable_across_journal_reload_and_runtime_rotation() {
    let w = World::new(false);
    let input = w.input("uncertain", "may arrive late");
    assert!(matches!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::InDoubt(_)
    ));
    let mut d = w.descriptor.clone();
    d.instance_id = crate::relay::store::random_uuid();
    fs::write_atomic(&w.paths.descriptor(SID), &serde_json::to_vec(&d).unwrap()).unwrap();
    assert!(matches!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::InDoubt(_)
    ));
    std::fs::remove_file(w.paths.descriptor(SID)).unwrap();
    assert!(matches!(
        outcome(w.outcome(&input, None)),
        InjectOutcome::InDoubt(_)
    ));
    w.wait_for_frame();
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn receiver_acceptance_survives_rotation_and_removal_but_content_and_binding_conflicts_refuse() {
    let w = World::new(true);
    let input = w.input("accepted", "owner text");
    assert_eq!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::Delivered
    );
    std::fs::remove_file(w.paths.descriptor(SID)).unwrap();
    assert_eq!(outcome(w.outcome(&input, None)), InjectOutcome::Delivered);
    let changed = w.input("accepted", "different text");
    assert!(matches!(
        outcome(w.outcome(&changed, Some(&|| true))),
        InjectOutcome::Refused(_)
    ));
    let mut moved = input.clone();
    moved.binding.recipient_id = "another-recipient".into();
    assert!(matches!(
        outcome(w.outcome(&moved, None)),
        InjectOutcome::Refused(_)
    ));
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn two_independent_core_calls_serialize_and_submit_the_same_uuid_once() {
    let w = World::new(true);
    let input = w.input("concurrent", "one exact input");
    std::thread::scope(|s| {
        let a = s.spawn(|| outcome(w.outcome(&input, Some(&|| true))));
        let b = s.spawn(|| outcome(w.outcome(&input, Some(&|| true))));
        for result in [a.join().unwrap(), b.join().unwrap()] {
            assert!(matches!(
                result,
                InjectOutcome::Delivered | InjectOutcome::Waiting(_)
            ));
        }
    });
    assert_eq!(outcome(w.outcome(&input, None)), InjectOutcome::Delivered);
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn admission_after_route_lock_wait_and_at_first_byte_preserves_retryable_denial() {
    let w = World::new(true);
    let input = w.input("held", "must wait");
    let shared = w.paths.shared(&input);
    durable_dirs(&shared, &w.paths.home).unwrap();
    let lock = fs::lock_exclusive(&shared.join(".lock")).unwrap();
    let valid = AtomicBool::new(true);
    let guard = CheckedAdmission(|| {
        if valid.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(waiting())
        }
    });
    std::thread::scope(|scope| {
        let work = scope.spawn(|| outcome(w.outcome(&input, Some(&guard))));
        valid.store(false, Ordering::SeqCst);
        drop(lock);
        assert!(matches!(work.join().unwrap(), InjectOutcome::Waiting(_)));
    });
    assert!(w.frames.lock().unwrap().is_empty());
    // Check 1 precedes preparation, 2 follows the writer lock, 3 is after
    // open/inode validation immediately before the first provider byte.
    for denied in [1, 2] {
        let checks = AtomicUsize::new(0);
        let guard = CheckedAdmission(|| {
            if checks.fetch_add(1, Ordering::SeqCst) == denied {
                Err(waiting())
            } else {
                Ok(())
            }
        });
        assert!(matches!(
            outcome(w.outcome(&input, Some(&guard))),
            InjectOutcome::Waiting(_)
        ));
        assert_eq!(checks.load(Ordering::SeqCst), denied + 1);
        assert!(w.frames.lock().unwrap().is_empty());
    }
    assert_eq!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::Delivered
    );
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn descriptor_rotation_and_pid_reuse_are_rechecked_after_preparation() {
    for rotate in [true, false] {
        let w = World::new(true);
        let input = w.input("changed", "must not arrive");
        let checks = AtomicUsize::new(0);
        let guard = CheckedAdmission(|| {
            if checks.fetch_add(1, Ordering::SeqCst) == 1 {
                if rotate {
                    let mut d = w.descriptor.clone();
                    d.instance_id = crate::relay::store::random_uuid();
                    fs::write_atomic(&w.paths.descriptor(SID), &serde_json::to_vec(&d).unwrap())
                        .unwrap();
                } else {
                    w.table
                        .processes
                        .lock()
                        .unwrap()
                        .get_mut(&w.descriptor.child_pid)
                        .unwrap()
                        .start += 1;
                }
            }
            Ok(())
        });
        assert!(matches!(
            outcome(w.outcome(&input, Some(&guard))),
            InjectOutcome::Refused(_)
        ));
        assert!(w.frames.lock().unwrap().is_empty());
    }
}

#[test]
fn malformed_unsafe_and_wrong_session_descriptors_never_reach_pipe() {
    for case in [
        "version",
        "session",
        "uuid",
        "directory",
        "fifo",
        "writable",
        "pid",
        "foreign",
        "log",
    ] {
        let w = World::new(true);
        let mut d = w.descriptor.clone();
        match case {
            "version" => d.version = 2,
            "session" => d.session_id = crate::relay::store::random_uuid(),
            "uuid" => d.instance_id = "spoof".into(),
            "directory" => {
                let original = d.directory.clone();
                d.directory = w.root.join("symlink");
                std::os::unix::fs::symlink(original, &d.directory).unwrap();
            }
            "fifo" => {
                let pipe = channel::input_path(&d.directory, SID);
                std::fs::remove_file(&pipe).unwrap();
                std::os::unix::fs::symlink(w.root.join("elsewhere"), pipe).unwrap();
            }
            "writable" => {
                std::fs::set_permissions(&d.receipts, std::fs::Permissions::from_mode(0o777))
                    .unwrap()
            }
            "pid" => d.child_pid = 0,
            "foreign" => d.directory = PathBuf::from("/"),
            "log" => std::fs::set_permissions(
                channel::log_path(&d.directory, SID),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap(),
            _ => unreachable!(),
        }
        fs::write_atomic(&w.paths.descriptor(SID), &serde_json::to_vec(&d).unwrap()).unwrap();
        assert!(
            matches!(
                outcome(w.outcome(&w.input(case, "blocked"), Some(&|| true))),
                InjectOutcome::Refused(_)
            ),
            "{case}"
        );
        assert!(w.frames.lock().unwrap().is_empty());
    }
}

#[test]
fn dead_receiver_waits_before_write_and_malformed_postwrite_receipt_is_in_doubt() {
    let w = World::new(false);
    let input = w.input("death", "uncertain");
    w.table
        .processes
        .lock()
        .unwrap()
        .remove(&w.descriptor.child_pid);
    assert!(matches!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::Waiting(_)
    ));
    assert!(w.frames.lock().unwrap().is_empty());
    let real = SystemProcesses::default()
        .process(w.descriptor.child_pid)
        .unwrap();
    w.table.insert(
        real.pid,
        FakeProcess {
            parent: real.parent,
            uid: real.uid,
            start: real.start,
            ..Default::default()
        },
    );
    assert!(matches!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::InDoubt(_)
    ));
    w.wait_for_frame();
    fs::write_atomic(
        &w.descriptor.receipts.join(format!("{}.json", input.uuid)),
        b"{bad",
    )
    .unwrap();
    assert!(matches!(
        outcome(w.outcome(&input, None)),
        InjectOutcome::InDoubt(_)
    ));
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

pub(crate) fn record_path(core: &Core, r: &Registration, d: &Delivery, text: &str) -> PathBuf {
    Paths::new(core).record(&Input::new(r, d, text))
}
pub(crate) fn registry_path(core: &Core) -> PathBuf {
    Paths::new(core).registry
}

#[test]
fn replaced_fifo_inode_is_refused_before_the_first_byte() {
    let w = World::new(true);
    let input = w.input("inode", "must not reach a replacement file");
    let decoy = Mutex::new(None);
    let changed = AtomicBool::new(false);
    let guard = CheckedAdmission(|| {
        if !changed.swap(true, Ordering::SeqCst) {
            let fifo = channel::input_path(&w.descriptor.directory, SID);
            std::fs::remove_file(&fifo).unwrap();
            let cpath = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
            *decoy.lock().unwrap() = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                    .open(fifo)
                    .unwrap(),
            );
        }
        Ok(())
    });
    assert!(matches!(
        outcome(w.outcome(&input, Some(&guard))),
        InjectOutcome::Refused(_)
    ));
    assert!(w.frames.lock().unwrap().is_empty());
    let mut bytes = [0; 4096];
    assert_eq!(
        decoy
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .read(&mut bytes)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn completed_and_failed_receipts_prove_input_acceptance_without_replay() {
    let w = World::new(true);
    let input = w.input("terminal", "original input");
    assert_eq!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::Delivered
    );
    let path = w.descriptor.receipts.join(format!("{}.json", input.uuid));
    let mut r: Value = read_json(&path).unwrap();
    for state in ["completed", "failed"] {
        r["state"] = json!(state);
        fs::write_atomic(&path, &serde_json::to_vec(&r).unwrap()).unwrap();
        assert_eq!(
            outcome(w.outcome(&input, Some(&|| false))),
            InjectOutcome::Delivered
        );
    }
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn unrecognized_or_queued_receipt_never_claims_provider_acceptance() {
    let w = World::new(true);
    let input = w.input("queued", "not yet accepted");
    let r = json!({"version":1,"session_id":SID,"uuid":input.uuid,"digest":input.digest,
        "instance_id":w.descriptor.instance_id,"state":"queued"});
    fs::write_atomic(
        &w.descriptor.receipts.join(format!("{}.json", input.uuid)),
        &serde_json::to_vec(&r).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::InDoubt(_)
    ));
    assert!(w.frames.lock().unwrap().is_empty());
}

#[test]
fn receipt_digest_matches_the_python_protocol_vector() {
    // Independently computed using Python hashlib.sha256 over UTF-8 with
    // NUL separators, not JSON encoding or the FIFO newline prefix.
    let sid = SID;
    let uuid = "a9e7f00d-0000-4000-8000-f5e2fef766f1";
    let digest = hash(format!("{sid}\0{uuid}\0plain λ\ninput"));
    assert_eq!(
        digest,
        "6ec4fead0a8659c872f71e25668f8fb20487866f04d2de35c2bc131a7988e637"
    );
}

#[test]
fn uncertain_send_is_fenced_across_independent_core_app_journals() {
    let w = World::new(false);
    let input = w.input("shared-fence", "never replay from another app");
    assert!(matches!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::InDoubt(_)
    ));
    w.wait_for_frame();
    // Even when no provider receipt can be observed, another app must see
    // the shared attempted marker instead of sending the same frame again.
    std::fs::remove_file(w.descriptor.receipts.join(format!("{}.json", input.uuid))).unwrap();
    std::fs::remove_file(w.paths.descriptor(SID)).unwrap();
    let mut other = w.paths.clone();
    other.journal = w.root.join("independent-app");
    let result = outcome(offer_route(
        &other,
        &input,
        &*w.table,
        Some(&|| true),
        Duration::from_millis(50),
        || true,
    ));
    assert!(matches!(result, InjectOutcome::InDoubt(_)), "{result:?}");
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn journal_preparation_failure_retries_only_after_both_markers_are_cleared() {
    for failures in [1, 2] {
        let w = World::new(true);
        let input = w.input("prepare", "never sent during preparation");
        let shared = w.paths.shared(&input).join(format!("{}.json", input.uuid));
        FAIL_SAVE.with(|fault| *fault.borrow_mut() = Some((shared, failures)));
        let result = outcome(w.outcome(&input, Some(&|| true)));
        assert!(w.frames.lock().unwrap().is_empty());
        if failures == 1 {
            assert!(matches!(result, InjectOutcome::Waiting(_)));
            assert_eq!(
                outcome(w.outcome(&input, Some(&|| true))),
                InjectOutcome::Delivered
            );
            assert_eq!(w.frames.lock().unwrap().len(), 1);
        } else {
            assert!(matches!(result, InjectOutcome::InDoubt(_)));
        }
    }
}

#[test]
fn accepted_rendering_changes_use_the_original_digest_but_message_changes_refuse() {
    let w = World::new(true);
    let r: Registration = serde_json::from_value(json!({"name":"worker","agentID":"recipient",
        "target":{"kind":"claude-terminal","id":SID},"baseURL":"https://relay.test",
        "registeredAt":"2026-12-06T00:00:00Z"}))
    .unwrap();
    let mut delivery = Delivery {
        id: "attachment".into(),
        message_id: "message-attachment".into(),
        sender_id: Some("owner".into()),
        text: Some("stored message".into()),
        attachments: vec![crate::relay::delivery::policy::Attachment {
            file_id: "file-one".into(),
            local: Some(Err("timeout".into())),
            ..Default::default()
        }],
        ..Default::default()
    };
    let rendered = Input::new(
        &r,
        &delivery,
        "stored message; attachment download timed out",
    );
    assert_eq!(
        outcome(w.outcome(&rendered, Some(&|| true))),
        InjectOutcome::Delivered
    );
    delivery.attachments[0].local = Some(Ok(PathBuf::from("/local/attachment")));
    delivery.attachments[0].fetch_hint = Some("changed local hint".into());
    let retry = Input::new(
        &r,
        &delivery,
        "stored message; attachment saved at local path",
    );
    assert_eq!(rendered.binding, retry.binding);
    assert_ne!(rendered.digest, retry.digest);
    assert_eq!(outcome(w.outcome(&retry, None)), InjectOutcome::Delivered);
    assert!(matches!(
        outcome(w.outcome(&w.input("attachment", "mutated stored message"), None)),
        InjectOutcome::Refused(_)
    ));
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn a_receipt_from_a_different_instance_cannot_settle_the_attempt() {
    let w = World::new(true);
    let input = w.input("instance", "original input");
    assert_eq!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::Delivered
    );
    let path = w.descriptor.receipts.join(format!("{}.json", input.uuid));
    let mut receipt: Value = read_json(&path).unwrap();
    let original = receipt.clone();
    receipt["instance_id"] = json!(crate::relay::store::random_uuid());
    fs::write_atomic(&path, &serde_json::to_vec(&receipt).unwrap()).unwrap();
    let lock = lock_route(&w.paths, &input).unwrap();
    assert!(matches!(
        outcome(w.outcome(&input, None)),
        InjectOutcome::Waiting(_)
    ));
    drop(lock);
    assert!(matches!(
        outcome(w.outcome(&input, None)),
        InjectOutcome::InDoubt(_)
    ));
    fs::write_atomic(&path, &serde_json::to_vec(&original).unwrap()).unwrap();
    assert_eq!(outcome(w.outcome(&input, None)), InjectOutcome::Delivered);

    let fresh = w.input("fresh-instance", "no attempt");
    receipt["uuid"] = json!(fresh.uuid);
    receipt["digest"] = json!(fresh.digest);
    fs::write_atomic(
        &w.descriptor.receipts.join(format!("{}.json", fresh.uuid)),
        &serde_json::to_vec(&receipt).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        outcome(w.outcome(&fresh, Some(&|| true))),
        InjectOutcome::Refused(_)
    ));
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn new_journal_links_are_synced_before_records_can_be_written() {
    let w = World::new(true);
    let search_only = w.root.join("search-only");
    let home = search_only.join("home");
    fs::create_private_dir_all(&home).unwrap();
    std::fs::set_permissions(&search_only, std::fs::Permissions::from_mode(0o311)).unwrap();
    let path = home.join("new/parents/records");
    let synced = Mutex::new(Vec::new());
    durable_dirs_with(&path, &home, |parent| {
        fs::sync_dir(parent)?;
        synced.lock().unwrap().push(parent.to_path_buf());
        Ok(())
    })
    .unwrap();
    let expected = [home.join("new/parents"), home.join("new"), home.clone()];
    assert_eq!(*synced.lock().unwrap(), expected);
    synced.lock().unwrap().clear();
    durable_dirs_with(&path, &home, |parent| {
        fs::sync_dir(parent)?;
        synced.lock().unwrap().push(parent.to_path_buf());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        *synced.lock().unwrap(),
        expected,
        "retry also persists links left by an earlier failed sync"
    );
    std::fs::set_permissions(&search_only, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        durable_dirs_with(&w.root.join("sync-failure/records"), &w.root, |_| Err(
            io::ErrorKind::Other.into()
        ))
        .is_err()
    );
}

#[test]
fn fresh_stale_descriptor_does_not_override_an_existing_native_route() {
    let w = World::new(true);
    let input = w.input("mobile", "mobile input");
    let mut stale = w.descriptor.clone();
    stale.directory = w.root.join("gone");
    fs::write_atomic(
        &w.paths.descriptor(SID),
        &serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        offer_route(&w.paths, &input, &*w.table, None, RECEIPT_WAIT, || true),
        Offer::Absent
    ));
    assert!(w.frames.lock().unwrap().is_empty());
}

#[test]
fn managed_and_mobile_select_one_route_across_app_journals() {
    let w = World::new(true);
    let mut mobile_paths = w.paths.clone();
    mobile_paths.journal = w.root.join("other-app");

    let mobile = w.input("mobile-first", "only the mobile journal can enqueue this");
    let route = lock_mobile_route(mobile_paths.clone(), mobile.clone()).unwrap();
    route.claim().unwrap();
    drop(route);
    assert!(matches!(
        outcome(w.outcome(&mobile, Some(&|| true))),
        InjectOutcome::Waiting(_)
    ));
    assert!(matches!(
        lock_mobile_route(w.paths.clone(), mobile.clone()),
        Err(InjectOutcome::Waiting(_))
    ));
    assert!(lock_mobile_route(mobile_paths.clone(), mobile).is_ok());
    assert!(w.frames.lock().unwrap().is_empty());

    let managed = w.input("managed-first", "only the FIFO can receive this");
    assert_eq!(
        outcome(w.outcome(&managed, Some(&|| true))),
        InjectOutcome::Delivered,
    );
    assert!(matches!(
        lock_mobile_route(mobile_paths, managed),
        Err(InjectOutcome::Delivered)
    ));
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn mobile_preference_is_sampled_again_after_the_route_lock() {
    let w = World::new(true);
    let input = w.input("preference", "mobile now");
    let lock = lock_route(&w.paths, &input).unwrap();
    let enabled = AtomicBool::new(false);
    let (sampled, first_sample) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let probe = scope.spawn(|| {
            offer_route(&w.paths, &input, &*w.table, None, RECEIPT_WAIT, || {
                let current = enabled.load(Ordering::SeqCst);
                sampled.send(()).unwrap();
                current
            })
        });
        first_sample.recv_timeout(LOCK_WAIT).unwrap();
        enabled.store(true, Ordering::SeqCst);
        drop(lock);
        assert!(matches!(probe.join().unwrap(), Offer::Absent));
    });
    assert!(w.frames.lock().unwrap().is_empty());
}

#[test]
fn unreadable_discovery_defers_without_terminal_failure() {
    let w = World::new(true);
    let input = w.input("unreadable", "retry after the journal is readable");
    let record = w.paths.record(&input);
    fs::create_private_dir_all(record.parent().unwrap()).unwrap();
    fs::write_atomic(&record, b"invalid record").unwrap();
    let result = outcome(w.outcome(&input, None));
    assert!(matches!(result, InjectOutcome::Waiting(_)), "{result:?}");
    let lock = lock_route(&w.paths, &input).unwrap();
    let shared = w.paths.shared(&input).join(format!("{}.json", input.uuid));
    save(
        &w.paths,
        &shared,
        &Record {
            version: 1,
            binding: input.binding.clone(),
            uuid: input.uuid.clone(),
            digest: input.digest.clone(),
            descriptor: w.descriptor.clone(),
            attempted: true,
        },
    )
    .unwrap();
    let result = outcome(w.outcome(&input, None));
    assert!(matches!(result, InjectOutcome::Waiting(_)), "{result:?}");
    drop(lock);
    let result = outcome(w.outcome(&input, None));
    assert!(matches!(result, InjectOutcome::InDoubt(_)), "{result:?}");
    std::fs::remove_file(shared).unwrap();
    std::fs::remove_file(record).unwrap();
    assert!(prior_record(&w.paths, &input).unwrap().is_none());
}

// Re-enter only this test in a child test process to exercise the OS file
// lock and independent app-data journal without starting another agent.
#[test]
fn independent_process_offer_helper() {
    let Some(path) = std::env::var_os("RELAY_MANAGED_NATIVE_TEST_REQUEST") else {
        return;
    };
    let request: Value = read_json(Path::new(&path)).unwrap();
    let record: Record = serde_json::from_value(request["record"].clone()).unwrap();
    let input = Input {
        binding: record.binding,
        uuid: record.uuid,
        digest: record.digest,
        text: request["text"].as_str().unwrap().into(),
    };
    let paths = Paths {
        home: PathBuf::from(request["home"].as_str().unwrap()),
        registry: PathBuf::from(request["registry"].as_str().unwrap()),
        journal: PathBuf::from(request["journal"].as_str().unwrap()),
    };
    let deadline = Instant::now() + RECEIPT_WAIT;
    loop {
        let result = outcome(offer(
            &paths,
            &input,
            &SystemProcesses::default(),
            Some(&|| true),
            RECEIPT_WAIT,
        ));
        if result == InjectOutcome::Delivered {
            break;
        }
        assert!(matches!(result, InjectOutcome::Waiting(_)), "{result:?}");
        assert!(Instant::now() < deadline, "active attempt did not settle");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_active_writer_marker_waits_until_its_zero_byte_rollback_is_known() {
    let w = World::new(true);
    let input = w.input("active-writer", "must not be failed before submission");
    let held = channel::hold_writer_for_test();
    let valid = AtomicBool::new(true);
    let guard = CheckedAdmission(|| {
        if valid.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(waiting())
        }
    });
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| outcome(w.outcome(&input, Some(&guard))));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !w.paths.record(&input).exists() {
            assert!(Instant::now() < deadline, "writer did not persist attempt");
            std::thread::yield_now();
        }
        assert!(matches!(
            outcome(w.outcome(&input, None)),
            InjectOutcome::Waiting(_)
        ));
        assert!(w.frames.lock().unwrap().is_empty());
        valid.store(false, Ordering::SeqCst);
        drop(held);
        assert!(matches!(writer.join().unwrap(), InjectOutcome::Waiting(_)));
    });
    assert_eq!(
        outcome(w.outcome(&input, Some(&|| true))),
        InjectOutcome::Delivered
    );
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}

#[test]
fn independent_core_processes_with_separate_app_journals_submit_once() {
    let w = World::new(true);
    let input = w.input("process-lock", "one provider input across processes");
    let record = Record {
        version: 1,
        binding: input.binding.clone(),
        uuid: input.uuid.clone(),
        digest: input.digest.clone(),
        descriptor: w.descriptor.clone(),
        attempted: false,
    };
    let mut children = Vec::new();
    for app in ["app-a", "app-b"] {
        let request = w.root.join(format!("{app}.json"));
        fs::write_atomic(
            &request,
            &serde_json::to_vec(&json!({
                "record":record,"text":input.text,"registry":w.paths.registry,
                "home":w.paths.home,
                "journal":w.root.join(app)
            }))
            .unwrap(),
        )
        .unwrap();
        children.push(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "relay::managed_native::tests::independent_process_offer_helper",
                    "--test-threads=1",
                ])
                .env("RELAY_MANAGED_NATIVE_TEST_REQUEST", request)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(w.frames.lock().unwrap().len(), 1);
}
