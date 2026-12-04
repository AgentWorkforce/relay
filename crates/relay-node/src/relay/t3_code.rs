//! Process evidence for the native Windows T3 Code desktop backend.

use super::process::{ProcessInfo, ProcessTable, StartClock};
use std::path::{Path, PathBuf};

const SERVER_ENTRY: &str = "apps/server/dist/bin.mjs";
const SERVER_ARCHIVES: [&str; 2] = ["server.asar", "app.asar"];

pub(super) fn windows_path(path: &Path) -> String {
    let path = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    match path.strip_prefix("//?/") {
        Some(path) => path.to_owned(),
        None => path,
    }
}

/// Default Electron installer layouts, with the Windows product name as both
/// the install directory and the image name. A portable binary or one copied
/// into a project directory does not identify the desktop host.
pub(super) fn windows_app(executable: &Path) -> bool {
    let path = windows_path(executable);
    let mut components = path.split('/');
    let Some(drive) = components.next() else {
        return false;
    };
    if !matches!(drive.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()) {
        return false;
    }
    let components: Vec<_> = components.collect();
    let (product, image) = match components.as_slice() {
        ["users", user, "appdata", "local", "programs", product, image]
            if !matches!(*user, "" | "." | "..") =>
        {
            (product, image)
        }
        ["program files" | "program files (x86)", product, image] => (product, image),
        _ => return false,
    };
    image.strip_suffix(".exe") == Some(*product)
        && (*product == "t3 code"
            || product
                .strip_prefix("t3 code (")
                .and_then(|channel| channel.strip_suffix(')'))
                .is_some_and(|channel| {
                    !channel.is_empty() && channel.chars().all(char::is_alphanumeric)
                }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Backend {
    pub process: ProcessInfo,
    pub executable: PathBuf,
    pub entry: PathBuf,
}

/// The native backend runs the installed Electron image as Node, with the
/// packaged server entry in argv, under the desktop's own process.
pub(super) fn windows_backend(table: &dyn ProcessTable, uid: u32, pid: i32) -> Option<Backend> {
    if table.start_clock() != StartClock::Windows {
        return None;
    }
    let table = table.uncached().unwrap_or(table);
    let process = table
        .process(pid)
        .filter(|p| p.uid == uid && p.parent > 1)?;
    let executable = table.executable(pid).filter(|path| windows_app(path))?;
    let app = table.process(process.parent).filter(|p| p.uid == uid)?;
    let app_executable = table.executable(app.pid)?;
    if windows_path(&app_executable) != windows_path(&executable) {
        return None;
    }
    let directory = windows_path(&executable);
    let (directory, _) = directory.rsplit_once('/')?;
    let arguments = table.arguments(pid);
    // The packaged backend optionally puts its compile-cache preload first.
    let argv = arguments.get(1..)?;
    let packaged = if let [flag, preload, remaining @ ..] = argv {
        if flag == "--require" {
            if windows_path(Path::new(preload))
                != format!("{directory}/resources/app.asar/dist-electron/compilecache.cjs")
            {
                return None;
            }
            remaining
        } else {
            argv
        }
    } else {
        argv
    };
    let [first, flag, fd] = packaged else {
        return None;
    };
    if flag != "--bootstrap-fd" || fd != "3" {
        return None;
    }
    let entry = windows_path(Path::new(first));
    (SERVER_ARCHIVES
        .iter()
        .any(|archive| entry == format!("{directory}/resources/{archive}/{SERVER_ENTRY}"))
        && table.process(pid) == Some(process)
        && table.process(app.pid) == Some(app)
        && !table.zombie(pid)
        && !table.zombie(app.pid))
    .then_some(Backend {
        process,
        executable,
        entry: PathBuf::from(first),
    })
}
