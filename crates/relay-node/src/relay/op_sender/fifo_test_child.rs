//! Test-owned process boundary for a potentially blocking FIFO read.
//! Child output stays captured; only the outer named test is reported. No
//! installed Core, provider or shared process is signalled by this helper.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CHILD: &str = "RELAY_OWNED_FIFO_TEST_CHILD";
const HOME: &str = "RELAY_OWNED_FIFO_TEST_HOME";

struct OwnedChild(Option<std::process::Child>);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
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
    fn loading_observed(&mut self, present: bool, observed: Instant) {
        if self.load_deadline.is_none() && present && observed < self.startup_deadline {
            self.load_deadline = Some(observed + self.scenario_budget);
        }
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
    let output = tempfile::tempfile().unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .env(HOME, &home)
        // Nested fake/Harness storage belongs to this exact child too.
        .env("TMPDIR", &home)
        .stdout(std::process::Stdio::from(output.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(output.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let mut owned = OwnedChild(Some(child));
    // From this point unknown process state must preserve backing storage.
    let home = owned_home.keep();
    let mut budget = PhaseBudget {
        startup_deadline: Instant::now() + Duration::from_secs(10),
        scenario_budget,
        load_deadline: None,
    };
    let mut expired = false;
    let status = loop {
        let loading = home.join("fifo-loading").exists();
        budget.loading_observed(loading, Instant::now());
        match owned.0.as_mut().unwrap().try_wait() {
            Ok(Some(status)) => {
                expired = budget.expired(Instant::now());
                break status;
            }
            Ok(None) => {}
            Err(error) => panic!(
                "owned FIFO child state unknown; home retained at {}: {error}",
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
    let completed =
        std::fs::read(home.join("fifo-completed")).ok().as_deref() == Some(b"complete\n");
    std::fs::remove_dir_all(&home).expect("remove only reaped child's owned home");
    assert!(!expired && status.success() && started && completed,
        "owned FIFO reader did not finish its actual assertions: expired={expired}, status={status}, started={started}, completed={completed}");
    None
}

pub(crate) fn loading(home: &Path) {
    std::fs::write(home.join("fifo-loading"), b"loading\n").unwrap();
}

pub(crate) fn complete(home: &Path) {
    std::fs::write(home.join("fifo-completed"), b"complete\n").unwrap();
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
}
