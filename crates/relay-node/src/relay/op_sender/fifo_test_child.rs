//! Test-owned process boundary for a potentially blocking FIFO read.
//! Child output stays captured; only the outer named test is reported. No
//! installed Core, provider or shared process is signalled by this helper.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CHILD: &str = "RELAY_OWNED_FIFO_TEST_CHILD";
const HOME: &str = "RELAY_OWNED_FIFO_TEST_HOME";

struct OwnedChild(Option<std::process::Child>, Option<tempfile::TempDir>);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        // None is set only after try_wait(Some)/wait confirmed actual exit.
        let reaped = match self.0.as_mut() {
            Some(child) => {
                let _ = child.kill();
                match child.wait() {
                    Ok(status) => {
                        #[cfg(test)]
                        actual_reap_probe::observed(child.id(), status);
                        true
                    }
                    Err(_) => false,
                }
            }
            None => true,
        };
        if let Some(home) = self.1.take() {
            if reaped {
                drop(home);
            } else {
                // An unknown writer must retain its backing home.
                let _ = home.keep();
            }
        }
    }
}

// A test-only witness of the actual owned wait result, not home removal or
// a timer. A caller cannot fabricate completion merely by dropping Child.
#[cfg(test)]
mod actual_reap_probe {
    thread_local! { static REAPED: std::cell::RefCell<Vec<(u32, std::process::ExitStatus)>> = const { std::cell::RefCell::new(Vec::new()) }; }
    pub fn observed(pid: u32, status: std::process::ExitStatus) {
        REAPED.with(|slot| slot.borrow_mut().push((pid, status)));
    }
    pub fn take(pid: u32) -> Option<std::process::ExitStatus> {
        REAPED.with(|slot| {
            let mut held = slot.borrow_mut();
            let at = held.iter().position(|(child, _)| *child == pid)?;
            Some(held.remove(at).1)
        })
    }
}

// The observation time is sampled AFTER filesystem/process observation.
// Conservative observation deadlines cannot grant time to a late marker or
// count a child first observed completed after its phase budget as on time.
struct PhaseBudget {
    startup_deadline: Instant,
    scenario_budget: Duration,
    load_deadline: Option<Instant>,
}
impl PhaseBudget {
    fn loading_observed(&mut self, present: bool, observed: Instant) -> bool {
        if self.load_deadline.is_none() && present && observed < self.startup_deadline {
            // This budget is installed BEFORE the parent writes its ACK.
            self.load_deadline = Some(observed + self.scenario_budget);
            return true;
        }
        false
    }
    fn completed_on_time(&self, observed: Instant) -> bool {
        self.load_deadline.is_some() && !self.expired(observed)
    }
    fn expired(&self, observed: Instant) -> bool {
        observed >= self.load_deadline.unwrap_or(self.startup_deadline)
    }
}

pub(crate) fn home(full_name: &str) -> Option<PathBuf> {
    home_with_budget(full_name, Duration::from_secs(2))
}

/// A whole HTTP/settlement scenario has its own finite process budget. The
/// two-second actual open-boundary controls keep using `home` unchanged.
pub(crate) fn home_with_budget(full_name: &str, scenario_budget: Duration) -> Option<PathBuf> {
    home_owned(full_name, scenario_budget, false)
}

/// Drain fixtures cannot safely detach the actual daemon/outer-lock owner.
/// Capture their output and supervise this exact process, with child-only TLS
/// root cleanup so no extra inheriting TLS subprocess is needed.
pub(crate) fn home_with_clean_tls_budget(
    full_name: &str,
    scenario_budget: Duration,
) -> Option<PathBuf> {
    home_owned(full_name, scenario_budget, true)
}

fn home_owned(full_name: &str, scenario_budget: Duration, clean_tls: bool) -> Option<PathBuf> {
    let name = full_name.split_once("::").expect("qualified test name").1;
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return Some(
            std::env::var_os(HOME)
                .map(PathBuf::from)
                .expect("owned FIFO home"),
        );
    }
    // Spawn preparation has no live child and retains ordinary RAII cleanup.
    let owned_home = tempfile::tempdir().unwrap();
    let home = owned_home.path().to_path_buf();
    let mut output = tempfile::tempfile().unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .env(HOME, &home)
        // Nested fake/Harness storage belongs to this exact child too.
        .env("TMPDIR", &home)
        .stdout(std::process::Stdio::from(output.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(output.try_clone().unwrap()));
    // Windows temp_dir reads TMP/TEMP rather than TMPDIR. Keep nested
    // fixture homes inside this exact child-owned containment directory.
    #[cfg(windows)]
    command.env("TMP", &home).env("TEMP", &home);
    if clean_tls {
        command
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR");
    }
    let child = command.spawn().unwrap();
    // The guard owns both child and backing home, including panic paths
    // while writing ACK. Only a confirmed reap permits directory cleanup.
    let mut owned = OwnedChild(Some(child), Some(owned_home));
    let mut budget = PhaseBudget {
        startup_deadline: Instant::now() + Duration::from_secs(10),
        scenario_budget,
        load_deadline: None,
    };
    let mut expired = false;
    let mut acknowledged = false;
    let status = loop {
        let loading =
            std::fs::read(home.join("fifo-loading")).ok().as_deref() == Some(b"loading\n");
        if budget.loading_observed(loading, Instant::now()) {
            std::fs::write(home.join("fifo-start-ack"), b"start\n")
                .expect("acknowledge only after installing the owned scenario deadline");
            acknowledged = true;
        }
        match owned.0.as_mut().unwrap().try_wait() {
            Ok(Some(status)) => {
                expired = !acknowledged || !budget.completed_on_time(Instant::now());
                break status;
            }
            Ok(None) => {}
            Err(error) => panic!(
                "owned FIFO child state unknown; backing home at {} is retained unless cleanup confirms reap: {error}",
                home.display()
            ),
        }
        if budget.expired(Instant::now()) {
            expired = true;
            // This exact Child was spawned above. Kill then wait even if kill
            // reports an already-exited process. A reap error retains storage.
            let _ = owned.0.as_mut().unwrap().kill();
            break owned
                .0
                .as_mut()
                .unwrap()
                .wait()
                .expect("owned FIFO child reaped before cleanup");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // try_wait(Some) or wait returned a real exit status; no live writer remains.
    owned.0.take();
    let started = std::fs::read(home.join("fifo-loading")).ok().as_deref() == Some(b"loading\n");
    let child_started =
        std::fs::read(home.join("fifo-started")).ok().as_deref() == Some(b"started\n");
    let completed =
        std::fs::read(home.join("fifo-completed")).ok().as_deref() == Some(b"complete\n");
    let passed =
        !expired && status.success() && started && acknowledged && child_started && completed;
    // Read only after try_wait(Some)/wait has reaped this exact owned child.
    // Successful runs remain quiet; arbitrary output size cannot grow memory.
    let diagnostics = if passed {
        String::new()
    } else {
        failure_diagnostics(&mut output)
    };
    std::fs::remove_dir_all(&home).expect("remove only reaped child's owned home");
    assert!(passed,
        "owned FIFO reader did not finish its actual assertions: expired={expired}, status={status}, started={started}, acknowledged={acknowledged}, child_started={child_started}, completed={completed}\n{diagnostics}");
    None
}

// A one-shot observer on this exact test worker, never an artificial wait.
// It reports the production loading loop actually observed a missing ACK.
#[cfg(test)]
mod missing_ack_probe {
    thread_local! { static SIGNAL: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::RefCell::new(None) }; }
    pub struct Guard;
    pub fn arm(sender: std::sync::mpsc::Sender<()>) -> Guard {
        SIGNAL.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(sender);
        });
        Guard
    }
    pub fn observe() {
        let sender = SIGNAL.with(|slot| slot.borrow_mut().take());
        if let Some(sender) = sender {
            let _ = sender.send(());
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            SIGNAL.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
}

pub(crate) fn loading(home: &Path) {
    std::fs::write(home.join("fifo-loading"), b"loading\n").unwrap();
    // A descheduled parent cannot let the child consume an unmeasured scenario
    // budget. It installs that budget, then acknowledges this exact owned home.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let acknowledged =
            std::fs::read(home.join("fifo-start-ack")).ok().as_deref() == Some(b"start\n");
        let now = Instant::now();
        assert!(
            now < deadline,
            "owned FIFO parent did not acknowledge scenario start"
        );
        if acknowledged {
            std::fs::write(home.join("fifo-started"), b"started\n").unwrap();
            return;
        }
        #[cfg(test)]
        missing_ack_probe::observe();
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn complete(home: &Path) {
    assert_eq!(
        std::fs::read(home.join("fifo-started")).unwrap(),
        b"started\n",
        "completion requires a child-observed parent ACK"
    );
    std::fs::write(home.join("fifo-completed"), b"complete\n").unwrap();
}

fn failure_diagnostics(output: &mut std::fs::File) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    const LIMIT: u64 = 16_384;
    let mut read = || -> std::io::Result<String> {
        let length = output.metadata()?.len();
        let start = length.saturating_sub(LIMIT);
        let begins_line = if start == 0 {
            true
        } else {
            output.seek(SeekFrom::Start(start - 1))?;
            let mut previous = [0u8; 1];
            output.read_exact(&mut previous)?;
            previous[0] == b'\n'
        };
        output.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        output.take(LIMIT).read_to_end(&mut bytes)?;
        // Never expose the suffix of a credential whose prefix was outside
        // the bounded tail. Drop the first incomplete line before redaction.
        if !begins_line {
            if let Some(newline) = bytes.iter().position(|b| *b == b'\n') {
                bytes.drain(..=newline);
            } else {
                bytes.clear();
            }
        }
        Ok(redacted_excerpt(&String::from_utf8_lossy(&bytes)))
    };
    read().unwrap_or_else(|_| "[owned child diagnostics unavailable]".into())
}

fn redacted_excerpt(captured: &str) -> String {
    let mut safe = String::new();
    let mut at = 0;
    while at < captured.len() {
        let rest = &captured[at..];
        // Keep boundary and full credential alphabet aligned with the frozen
        // owned-process helper's TOKEN scrubber, plus the actual ar_ag_ family.
        // A slash/plus/equals or
        // tilde is part of a token, never a safe point to expose its suffix.
        let boundary = at == 0 || !captured.as_bytes()[at - 1].is_ascii_alphanumeric();
        let token_byte = |b: u8| b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b);
        if boundary
            && [
                "sh_at_", "sh_wk_", "sh_lt_", "ar_ws_", "ar_ag_", "rg_", "rgn_", "at_", "rk_",
            ]
            .iter()
            .any(|prefix| {
                rest.starts_with(prefix)
                    && rest
                        .as_bytes()
                        .get(prefix.len())
                        .is_some_and(|b| token_byte(*b))
            })
        {
            let length = rest.bytes().take_while(|b| token_byte(*b)).count();
            safe.push_str("[REDACTED_TEST_BEARER]");
            at += length;
        } else {
            let ch = rest.chars().next().unwrap();
            safe.push(ch);
            at += ch.len_utf8();
        }
    }
    let mut tail: Vec<char> = safe.chars().rev().take(4096).collect();
    tail.reverse();
    tail.into_iter().collect()
}

#[cfg(test)]
mod phase_budget_tests {
    use super::*;
    #[test]
    fn late_loading_and_late_completed_observations_cannot_extend_owned_child_budget() {
        let epoch = Instant::now();
        let fresh = || PhaseBudget {
            startup_deadline: epoch + Duration::from_secs(10),
            scenario_budget: Duration::from_secs(2),
            load_deadline: None,
        };
        let mut late_loading_and_complete = fresh();
        late_loading_and_complete.loading_observed(true, epoch + Duration::from_secs(11));
        assert!(late_loading_and_complete.load_deadline.is_none());
        assert!(
            late_loading_and_complete.expired(epoch + Duration::from_secs(11)),
            "even completed+marker observations after startup must fail"
        );
        let mut late_complete = fresh();
        late_complete.loading_observed(true, epoch + Duration::from_secs(9));
        assert!(
            late_complete.expired(epoch + Duration::from_secs(11)),
            "try_wait(Some) first observed at the deadline is not timely"
        );
        assert!(
            !late_complete.expired(epoch + Duration::from_secs(10)),
            "same loaded phase retains an ordinary on-time completion positive"
        );
        let mut exact_startup = fresh();
        exact_startup.loading_observed(true, epoch + Duration::from_secs(10));
        assert!(
            exact_startup.load_deadline.is_none()
                && exact_startup.expired(epoch + Duration::from_secs(10))
        );
    }
    #[test]
    fn completion_requires_parent_acknowledged_scenario_not_the_startup_budget() {
        let epoch = Instant::now();
        let mut budget = PhaseBudget {
            startup_deadline: epoch + Duration::from_secs(10),
            scenario_budget: Duration::from_secs(2),
            load_deadline: None,
        };
        assert!(
            !budget.completed_on_time(epoch + Duration::from_secs(3)),
            "a child finishing before the startup timeout without a measured scenario must fail"
        );
        assert!(budget.loading_observed(true, epoch + Duration::from_secs(4)));
        assert!(budget.completed_on_time(epoch + Duration::from_secs(5)));
        assert!(!budget.completed_on_time(epoch + Duration::from_secs(6)));
        assert!(
            !budget.loading_observed(true, epoch + Duration::from_secs(7)),
            "no second budget"
        );
        assert!(!budget.completed_on_time(epoch + Duration::from_secs(7)));
    }
    #[cfg(windows)]
    #[test]
    fn owned_child_tempfiles_stay_inside_its_physical_home_on_windows() {
        let Some(home) = home(concat!(
            module_path!(),
            "::",
            "owned_child_tempfiles_stay_inside_its_physical_home_on_windows"
        )) else {
            return;
        };
        loading(&home);
        let nested = tempfile::tempdir().unwrap();
        assert!(
            std::fs::canonicalize(nested.path())
                .unwrap()
                .starts_with(std::fs::canonicalize(&home).unwrap()),
            "an actual tempfile home stays under the supervised child's physical home"
        );
        drop(nested);
        complete(&home);
    }

    #[test]
    fn n39_owned_fifo_home_is_removed_after_actual_child_reap_on_ack_failure_or_unwind() {
        const CONTROL: &str = "RELAY_FIFO_REAP_CLEANUP_CONTROL_CHILD";
        let full_name = concat!(
            module_path!(),
            "::",
            "n39_owned_fifo_home_is_removed_after_actual_child_reap_on_ack_failure_or_unwind"
        );
        let name = full_name.split_once("::").unwrap().1;
        const CONTROL_HOME: &str = "RELAY_FIFO_REAP_CLEANUP_CONTROL_HOME";
        if std::env::var(CONTROL).as_deref() == Ok(name) {
            // Stay alive until its actual supervisor starts cleanup. The
            // control has its own finite failure bound; no child is detached.
            let path = PathBuf::from(std::env::var_os(CONTROL_HOME).expect("owned control home"));
            std::fs::write(path.join("control-ready"), b"ready").unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while !path.join("control-release").exists() {
                assert!(
                    Instant::now() < deadline,
                    "owned control was not cleaned up"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            return;
        }
        for ack_failure in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().to_path_buf();
            if ack_failure {
                std::fs::create_dir(path.join("fifo-start-ack")).unwrap();
            }
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--test-threads=1"])
                .env(CONTROL, name)
                .env(CONTROL_HOME, &path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            let mut owned = OwnedChild(Some(child), Some(home));
            let deadline = Instant::now() + Duration::from_secs(5);
            let ready = loop {
                if path.join("control-ready").is_file() {
                    break Instant::now() < deadline;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            let alive_before_cleanup = matches!(owned.0.as_mut().unwrap().try_wait(), Ok(None));
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _owned = owned;
                if ack_failure {
                    std::fs::write(path.join("fifo-start-ack"), b"start\n")
                        .expect("controlled ACK write refuses an existing directory");
                } else {
                    panic!("controlled owned-child supervisor unwind");
                }
            }))
            .is_err();
            let exact_reap = actual_reap_probe::take(pid);
            assert!(
                ready && alive_before_cleanup,
                "the exact control child remains live until supervisor cleanup"
            );
            assert!(
                exact_reap.is_some(),
                "actual wait returned a status for this exact PID"
            );
            assert!(
                unwound && !path.exists(),
                "confirmed actual child reap owns home cleanup on both exceptional paths"
            );
        }
    }

    #[test]
    fn actual_loading_waits_for_parent_ack_before_scenario_completion() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let _probe = missing_ack_probe::arm(waiting_tx);
                loading(path);
                complete(path); // actual completion requires loading saw ACK
                let _ = done_tx.send(());
            });
            // Leave scheduling headroom inside loading's unchanged ten-second
            // ACK budget; success still requires the actual missing-ACK loop.
            let observed_missing = waiting_rx.recv_timeout(Duration::from_secs(5)).is_ok();
            let announced = std::fs::read(path.join("fifo-loading")).ok();
            let before = done_rx.try_recv();
            // Always ACK and join the real worker before any assertion/home
            // cleanup, even when the actual missing-ACK witness did not arrive.
            let acknowledged = std::fs::write(path.join("fifo-start-ack"), b"start\n");
            let after = done_rx.recv_timeout(Duration::from_secs(1));
            let joined = worker.join();
            assert!(
                observed_missing,
                "actual loading loop observed missing ACK, not just its pre-wait marker"
            );
            assert_eq!(announced.as_deref(), Some(b"loading\n".as_slice()));
            assert_eq!(before, Err(std::sync::mpsc::TryRecvError::Empty));
            assert!(acknowledged.is_ok() && after.is_ok() && joined.is_ok());
            assert_eq!(
                std::fs::read(path.join("fifo-started")).unwrap(),
                b"started\n"
            );
            assert_eq!(
                std::fs::read(path.join("fifo-completed")).unwrap(),
                b"complete\n"
            );
        });
    }
    #[test]
    fn bounded_failure_excerpt_preserves_assertion_and_redacts_test_credentials() {
        use std::io::Write as _;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"prefix rg_hidden_credential").unwrap();
        file.write_all(&vec![b'x'; 20_000]).unwrap();
        file.write_all(b"\nassert fixture.rs:42 expected=7 actual=9 rg_fake at_other sh_at_device sh_wk_workspace rk_request\n").unwrap();
        let text = failure_diagnostics(&mut file);
        assert!(text.contains("fixture.rs:42 expected=7 actual=9"));
        for raw in [
            "rg_hidden_credential",
            "rg_fake",
            "at_other",
            "sh_at_device",
            "sh_wk_workspace",
            "rk_request",
        ] {
            assert!(!text.contains(raw));
        }
        assert_eq!(text.matches("[REDACTED_TEST_BEARER]").count(), 5);
        assert!(text.chars().count() <= 4096);
    }

    #[test]
    fn failure_excerpt_covers_full_owned_token_alphabet_and_truncated_utf8_boundaries() {
        use std::io::Write as _;
        let tokens = [
            "sh_at_abc/def+ghi=~._-",
            "sh_wk_abc/def+ghi=~._-",
            "sh_lt_abc/def+ghi=~._-",
            "ar_ws_abc/def+ghi=~._-",
            "ar_ag_abc/def+ghi=~._-",
            "rg_abc/def+ghi=~._-",
            "rgn_abc/def+ghi=~._-",
            "at_abc/def+ghi=~._-",
            "rk_abc/def+ghi=~._-",
        ];
        let text = redacted_excerpt(&format!("assert café.rs:42 [{}] prefix_rg_nested/secret+tail== wordrg_identifier 1rg_identifier", tokens.join(" ")));
        assert!(text.contains("café.rs:42"));
        assert!(text.contains("wordrg_identifier 1rg_identifier"));
        assert_eq!(text.matches("[REDACTED_TEST_BEARER]").count(), 10);
        assert_eq!(
            redacted_excerpt("é ar_ag_abc/def+ghi=~._- prefix_ar_ag_nested/secret+tail== wordar_ag_identifier 1ar_ag_identifier"),
            "é [REDACTED_TEST_BEARER] prefix_[REDACTED_TEST_BEARER] wordar_ag_identifier 1ar_ag_identifier"
        );
        for raw in tokens {
            assert!(!text.contains(raw));
        }
        for suffix in ["def+ghi", "secret+tail", "abc/", "=~._-"] {
            assert!(!text.contains(suffix));
        }
        let mut captured = tempfile::tempfile().unwrap();
        captured.write_all(b"rg_outside_prefix/").unwrap();
        captured.write_all(&vec![b'x'; 20_000]).unwrap();
        captured.write_all(b"/must-not-leak+suffix==\nassert caf\xc3\xa9.rs:8 expected=1 actual=2 rgn_inside/secret+tail==\n").unwrap();
        let text = failure_diagnostics(&mut captured);
        assert!(text.contains("café.rs:8 expected=1 actual=2"));
        assert!(!text.contains("must-not-leak") && !text.contains("secret+tail"));
        assert_eq!(text.matches("[REDACTED_TEST_BEARER]").count(), 1);
        assert!(text.chars().count() <= 4096);
        let mut one_line = tempfile::tempfile().unwrap();
        one_line.write_all(b"rg_unseen_prefix/").unwrap();
        one_line.write_all(&vec![b'y'; 20_000]).unwrap();
        one_line.write_all(b"/also-must-not-leak+suffix==").unwrap();
        assert_eq!(
            failure_diagnostics(&mut one_line),
            "",
            "an unbounded partial credential line has no safe excerpt"
        );
    }
    #[test]
    fn failure_excerpt_keeps_a_complete_limit_sized_line_but_drops_a_partial_credential_line() {
        use std::io::Write as _;
        let tail = b" assert fixture.rs:88 expected=1 actual=2\n";
        let mut line = vec![b'x'; 16_384 - tail.len()];
        line.extend_from_slice(tail);
        for boundary in [false, true] {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(if boundary { b"boot\n" } else { b"rg_prefix/" })
                .unwrap();
            file.write_all(&line).unwrap();
            let text = failure_diagnostics(&mut file);
            if boundary {
                assert!(text.contains("fixture.rs:88 expected=1 actual=2"));
            } else {
                assert!(
                    text.is_empty(),
                    "a partial credential line has no safe excerpt"
                );
            }
            assert!(text.chars().count() <= 4096);
        }
    }
}
