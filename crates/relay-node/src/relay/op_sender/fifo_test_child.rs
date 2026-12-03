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

pub(crate) fn home(full_name: &str) -> Option<PathBuf> {
    let name = full_name.split_once("::").expect("qualified test name").1;
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return Some(
            std::env::var_os(HOME)
                .map(PathBuf::from)
                .expect("owned FIFO home"),
        );
    }
    // Keep immediately. If process ownership becomes unknown, no unwind may
    // erase the child's storage. Remove only after confirmed reaping below.
    let home = tempfile::tempdir().unwrap().keep();
    let output = tempfile::tempfile().unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .env(HOME, &home)
        .stdout(std::process::Stdio::from(output.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(output.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let mut owned = OwnedChild(Some(child));
    let startup_deadline = Instant::now() + Duration::from_secs(10);
    let mut load_deadline = None;
    let mut expired = false;
    let status = loop {
        if load_deadline.is_none() && home.join("fifo-loading").exists() {
            load_deadline = Some(Instant::now() + Duration::from_secs(2));
        }
        match owned.0.as_mut().unwrap().try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => panic!(
                "owned FIFO child state unknown; home retained at {}: {error}",
                home.display()
            ),
        }
        if Instant::now() >= load_deadline.unwrap_or(startup_deadline) {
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
