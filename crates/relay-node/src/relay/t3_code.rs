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

/// Default Electron installer layouts: the product directory used by older
/// installers, or the vendor's `t3code` directory. A portable binary or one
/// copied into a project directory does not identify the desktop host.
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
    let (directory, image) = match components.as_slice() {
        ["users", user, "appdata", "local", "programs", product, image]
            if !matches!(*user, "" | "." | "..") =>
        {
            (product, image)
        }
        ["program files" | "program files (x86)", product, image] => (product, image),
        _ => return false,
    };
    let Some(product) = image.strip_suffix(".exe") else {
        return false;
    };
    (*directory == product || *directory == "t3code")
        && (product == "t3 code"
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
            let preload = windows_path(Path::new(preload));
            if ![
                "dist-electron/compilecache.cjs",
                "apps/desktop/dist-electron/compilecache.cjs",
            ]
            .iter()
            .any(|entry| preload == format!("{directory}/resources/app.asar/{entry}"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    #[test]
    fn recognizes_installer_layouts_but_not_portable_or_mismatched_images() {
        for path in [
            r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code.exe",
            r"C:\Program Files\t3code\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\T3 Code (Beta)\T3 Code (Beta).exe",
            r"C:\Program Files\T3 Code\T3 Code.exe",
        ] {
            assert!(windows_app(Path::new(path)), "{path}");
        }
        for path in [
            r"C:\scratch\t3code\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\other\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\t3code\other.exe",
            r"C:\Users\me\AppData\Local\Programs\T3 Code\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code ().exe",
        ] {
            assert!(!windows_app(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn backend_accepts_both_packaged_preloads_and_rejects_foreign_paths() {
        let host = r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code (Beta).exe";
        let entry = r"C:\Users\me\AppData\Local\Programs\t3code\resources\server.asar\apps\server\dist\bin.mjs";
        let table = FakeProcesses {
            clock: Some(StartClock::Windows),
            ..Default::default()
        };
        table.insert(
            10,
            FakeProcess {
                parent: 1,
                start: 10,
                uid: 42,
                executable: Some(host.into()),
                ..Default::default()
            },
        );
        for (preload, accepted) in [
            (
                r"C:\Users\me\AppData\Local\Programs\t3code\resources\app.asar\dist-electron\compileCache.cjs",
                true,
            ),
            (
                r"C:\Users\me\AppData\Local\Programs\t3code\resources\app.asar\apps\desktop\dist-electron\compileCache.cjs",
                true,
            ),
            (r"C:\scratch\compileCache.cjs", false),
            (
                r"C:\Users\me\AppData\Local\Programs\other\resources\app.asar\apps\desktop\dist-electron\compileCache.cjs",
                false,
            ),
        ] {
            table.insert(
                11,
                FakeProcess {
                    parent: 10,
                    start: 11,
                    uid: 42,
                    executable: Some(host.into()),
                    arguments: [host, "--require", preload, entry, "--bootstrap-fd", "3"]
                        .map(str::to_owned)
                        .to_vec(),
                    ..Default::default()
                },
            );
            assert_eq!(
                windows_backend(&table, 42, 11).is_some(),
                accepted,
                "{preload}"
            );
        }
    }
}
