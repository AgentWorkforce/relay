//! Opening a browser is optional. The printed link also works on another device.

use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};

pub(super) fn open(approval: &str) {
    let has_display = ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()));
    if let Some(program) = opener(std::env::consts::OS, has_display) {
        let _ = launch(Command::new(program), approval);
    }
}

fn opener(os: &str, has_display: bool) -> Option<&'static str> {
    match os {
        "macos" => Some("open"),
        "linux" if !has_display => None,
        _ => Some("xdg-open"),
    }
}

fn launch(mut command: Command, approval: &str) -> std::io::Result<JoinHandle<()>> {
    command
        .arg(approval)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::relay::workspace::remove_workspace_key_env(&mut command);
    // xdg-open can stay alive for the lifetime of the browser. Start and
    // reap it off the polling path, independent of the login runtime.
    thread::Builder::new()
        .name("connect-browser".into())
        .spawn(move || {
            let _ = command.status();
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_linux_leaves_approval_to_the_printed_link() {
        assert_eq!(opener("linux", false), None);
        assert_eq!(opener("linux", true), Some("xdg-open"));
        assert_eq!(opener("macos", false), Some("open"));
    }

    #[test]
    fn missing_opener_is_nonfatal() {
        let dir = tempfile::tempdir().unwrap();
        let missing = Command::new(dir.path().join("missing-opener"));
        launch(missing, "https://example.invalid/approve")
            .unwrap()
            .join()
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn polling_can_start_while_the_opener_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("sh");
        // Bound the wait so a blocking launcher fails instead of hanging the suite.
        command.current_dir(dir.path()).args([
            "-c",
            r#"
            i=0
            while [ ! -f polling ]; do
                [ "$i" -lt 100 ] || exit 1
                i=$((i+1))
                sleep 0.05
            done
            printf %s "$1" > approved-url
            "#,
            "fake-opener",
        ]);
        let url = "https://example.invalid/approve?code=test&flow=connect";
        let worker = launch(command, url).unwrap();
        std::fs::write(dir.path().join("polling"), "").unwrap();
        worker.join().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("approved-url")).unwrap(),
            url
        );
    }
}
