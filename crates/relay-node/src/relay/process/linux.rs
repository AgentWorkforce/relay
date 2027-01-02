//! The process table on Linux, read from `/proc`.

use super::*;
use std::os::unix::fs::MetadataExt;
use std::{fs, io};

mod unix_diag;

fn proc(pid: i32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}"))
}

fn descriptor_files(
    fd_dir: &Path,
    mut read_link: impl FnMut(&Path) -> io::Result<PathBuf>,
) -> io::Result<impl Iterator<Item = io::Result<OpenedFile>>> {
    Ok(fs::read_dir(fd_dir)?.filter_map(move |entry| {
        let file = || {
            let fd = entry?.path();
            let path = match read_link(&fd) {
                Ok(path) => path,
                // A descriptor closed after enumeration no longer holds a file.
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            if !path.is_absolute() {
                return Ok(None);
            }
            // Follow the descriptor itself. It names the held inode even
            // if a descendant replaced the file at its path.
            Ok(Some(OpenedFile {
                birth_ns: birth_of_proc_fd(&fd),
                path,
            }))
        };
        file().transpose()
    }))
}

#[cfg(test)]
mod native_read_helper_tests {
    use super::*;

    #[test]
    fn native_read_helper_requires_the_actual_running_core_image_without_enabling_other_hooks() {
        let table = SystemProcesses::default();
        let pid = std::process::id() as i32;
        let own = std::env::current_exe().unwrap();
        assert!(table.is_trusted_native_read_helper(pid, &own));
        let other = tempfile::NamedTempFile::new().unwrap();
        assert!(!table.is_trusted_native_read_helper(pid, other.path()));
        assert!(!table.is_trusted_native_read_helper(-1, &own));
        // Copilot trust did not gain a Linux proof; the Antigravity hook
        // helper's is the same running-image proof.
        assert!(!table.is_trusted_relay_helper(pid, &own));
        assert!(table.is_trusted_antigravity_helper(pid, &own));
        assert!(!table.is_trusted_antigravity_helper(pid, other.path()));
        assert!(!table.is_trusted_antigravity_helper(-1, &own));
    }
}

/// The fields of `/proc/<pid>/stat` after the command name, which may
/// itself contain spaces and parentheses.
pub fn stat_fields(stat: &str) -> Vec<&str> {
    stat.rfind(')')
        .map(|end| stat[end + 1..].split_whitespace().collect())
        .unwrap_or_default()
}

impl ProcessTable for SystemProcesses {
    fn process(&self, pid: i32) -> Option<ProcessInfo> {
        if pid <= 0 {
            return None;
        }
        let directory = proc(pid);
        let stat = fs::read_to_string(directory.join("stat")).ok()?;
        let uid = fs::metadata(&directory).ok()?.uid();
        let fields = stat_fields(&stat);
        Some(ProcessInfo {
            pid,
            parent: fields.get(1)?.parse().ok()?,
            uid,
            start: fields.get(19)?.parse().ok()?,
        })
    }

    fn process_gone(&self, pid: i32) -> bool {
        pid <= 0
            || fs::metadata(proc(pid))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }

    fn zombie(&self, pid: i32) -> bool {
        pid > 0
            && fs::read_to_string(proc(pid).join("stat"))
                .is_ok_and(|stat| matches!(stat_fields(&stat).first().copied(), Some("Z" | "X")))
    }

    fn all_pids(&self) -> Vec<i32> {
        fs::read_dir("/proc")
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn executable(&self, pid: i32) -> Option<PathBuf> {
        fs::canonicalize(proc(pid).join("exe")).ok()
    }

    fn is_trusted_native_read_helper(&self, pid: i32, executable: &Path) -> bool {
        runs_this_core(pid, executable)
    }

    fn is_trusted_antigravity_helper(&self, pid: i32, executable: &Path) -> bool {
        runs_this_core(pid, executable)
    }

    fn is_trusted_antigravity(&self, pid: i32, executable: &Path) -> bool {
        let uid = crate::relay::peer::current_uid();
        in_antigravity_install(executable)
            && fs::metadata(executable).is_ok_and(|m| {
                m.is_file() && (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0
            })
            && runs_image(pid, executable)
    }

    fn is_trusted_antigravity_cli(&self, pid: i32, executable: &Path) -> bool {
        let uid = crate::relay::peer::current_uid();
        agy_location_trusted(executable, crate::relay::paths::home().ok())
            && fs::metadata(executable).is_ok_and(|m| {
                m.is_file() && (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0
            })
            && runs_image(pid, executable)
    }

    fn is_trusted_antigravity_bundle(&self, bundle: &Path) -> bool {
        let uid = crate::relay::peer::current_uid();
        bundle == Path::new(ANTIGRAVITY_INSTALL)
            && fs::symlink_metadata(bundle).is_ok_and(|m| {
                m.is_dir() && (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0
            })
    }

    fn is_trusted_codex(&self, executable: &Path) -> bool {
        trusted_codex_at(executable, crate::relay::codex_dirs::install_homes_here)
    }

    fn is_trusted_cursor(&self, executable: &Path) -> bool {
        let uid = crate::relay::peer::current_uid();
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        in_cursor_install(executable, &mounts)
            && fs::metadata(executable)
                .is_ok_and(|m| (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0)
    }

    /// The arguments and environment of one process: both are read between
    /// two reads of its start time, so a pid reused between the reads never
    /// mixes two processes' facts (retried, else answered empty).
    fn command_line(&self, pid: i32) -> CommandLine {
        let started = || self.process(pid).map(|info| info.start);
        for _ in 0..3 {
            let before = started();
            let line = CommandLine {
                arguments: self.arguments(pid),
                environment: fs::read(proc(pid).join("environ"))
                    .ok()
                    .map(|bytes| split_nul(&bytes)),
            };
            if before.is_some() && started() == before {
                return line;
            }
            if before.is_none() {
                break;
            }
        }
        CommandLine {
            arguments: Vec::new(),
            environment: None,
        }
    }

    fn arguments(&self, pid: i32) -> Vec<String> {
        fs::read(proc(pid).join("cmdline"))
            .map(|bytes| split_nul(&bytes))
            .unwrap_or_default()
    }

    fn open_files(&self, pid: i32) -> Vec<PathBuf> {
        self.opened_files(pid)
            .into_iter()
            .map(|file| file.path)
            .collect()
    }

    fn opened_files(&self, pid: i32) -> Vec<OpenedFile> {
        descriptor_files(&proc(pid).join("fd"), |fd| fs::read_link(fd))
            .map(|files| files.flatten().collect())
            .unwrap_or_default()
    }

    fn scan_open_files(&self, pid: i32) -> Result<Vec<PathBuf>, OpenFilesError> {
        Ok(self
            .scan_opened_files(pid)?
            .into_iter()
            .map(|file| file.path)
            .collect())
    }

    fn scan_opened_files(&self, pid: i32) -> Result<Vec<OpenedFile>, OpenFilesError> {
        let before = self.process(pid).ok_or(OpenFilesError::Unavailable)?;
        scan_descriptor_files(
            &proc(pid).join("fd"),
            |fd| fs::read_link(fd),
            || {
                self.process(pid)
                    .is_some_and(|after| after.start == before.start && after.uid == before.uid)
            },
        )
    }

    fn cwd(&self, pid: i32) -> Option<PathBuf> {
        fs::read_link(proc(pid).join("cwd")).ok()
    }

    fn unix_socket_paths(&self, pid: i32) -> UnixSocketPaths {
        let Some(process) = self.process(pid) else {
            return UnixSocketPaths::default();
        };
        let paths = unix_diag::socket_paths(&proc(pid).join("fd"));
        if self.process(pid) != Some(process) {
            return UnixSocketPaths::default();
        }
        paths
    }

    fn owns_tcp_listener(&self, pid: i32, host: &str, port: u16) -> bool {
        let sockets: std::collections::HashSet<u64> = fs::read_dir(proc(pid).join("fd"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .filter_map(|path| {
                let value = path.to_string_lossy();
                value
                    .strip_prefix("socket:[")?
                    .strip_suffix(']')?
                    .parse()
                    .ok()
            })
            .collect();
        if sockets.is_empty() {
            return false;
        }
        let wanted_address = match host {
            "127.0.0.1" => Some("0100007F"),
            "::1" => Some("00000000000000000000000001000000"),
            _ => None,
        };
        let Some(wanted_address) = wanted_address else {
            return false;
        };
        let wanted_port = format!("{port:04X}");
        let table = if host == "::1" { "tcp6" } else { "tcp" };
        fs::read_to_string(proc(pid).join("net").join(table))
            .ok()
            .is_some_and(|contents| {
                contents.lines().skip(1).any(|line| {
                    let fields: Vec<&str> = line.split_whitespace().collect();
                    let Some((address, found_port)) = fields.get(1).and_then(|v| v.split_once(':'))
                    else {
                        return false;
                    };
                    fields.get(3) == Some(&"0A")
                        && address == wanted_address
                        && found_port == wanted_port
                        && fields
                            .get(9)
                            .and_then(|inode| inode.parse::<u64>().ok())
                            .is_some_and(|inode| sockets.contains(&inode))
                })
            })
    }

    fn has_terminal(&self, pid: i32) -> bool {
        let stdin = fs::read_link(proc(pid).join("fd/0")).ok();
        let stat = fs::read_to_string(proc(pid).join("stat")).ok();
        let fields = stat.as_deref().map(stat_fields).unwrap_or_default();
        linux_has_terminal(stdin.as_deref(), fields.get(4).copied())
    }

    fn terminal_path(&self, pid: i32) -> Option<PathBuf> {
        use std::os::unix::fs::FileTypeExt;
        // A controlling tty can survive stdin redirection. Only a concrete
        // slave device visible as the same inode in our namespace is usable.
        let fd = proc(pid).join("fd/0");
        let path = fs::read_link(&fd).ok()?;
        let text = path.to_str()?;
        let number = text
            .strip_prefix("/dev/pts/")
            .or_else(|| text.strip_prefix("/dev/tty"))?;
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) || text == "/dev/tty0" {
            return None;
        }
        let named = fs::symlink_metadata(&path).ok()?;
        let held = fs::metadata(&fd).ok()?;
        if !named.file_type().is_char_device()
            || (named.dev(), named.ino(), named.rdev()) != (held.dev(), held.ino(), held.rdev())
            || fs::read_link(fd).ok()? != path
        {
            return None;
        }
        Some(path)
    }

    fn start_clock(&self) -> StartClock {
        StartClock::Ticks
    }
}

fn scan_descriptor_files(
    fd_dir: &Path,
    read_link: impl FnMut(&Path) -> io::Result<PathBuf>,
    is_current: impl FnOnce() -> bool,
) -> Result<Vec<OpenedFile>, OpenFilesError> {
    let files = descriptor_files(fd_dir, read_link)
        .and_then(Iterator::collect)
        .map_err(|_| OpenFilesError::Unavailable)?;
    // Only accept the observation for the process whose fd directory we read.
    if !is_current() {
        return Err(OpenFilesError::Unavailable);
    }
    Ok(files)
}

/// Whether `pid`'s running image is the file at `executable`: the inode
/// the kernel runs, not argv[0] or a pathname readlink returns (which may
/// have been replaced since exec).
fn runs_image(pid: i32, executable: &Path) -> bool {
    match (
        fs::metadata(proc(pid).join("exe")),
        fs::metadata(executable),
    ) {
        (Ok(running), Ok(file)) => running.dev() == file.dev() && running.ino() == file.ino(),
        _ => false,
    }
}

/// Whether `pid` runs this core's own image, which is also the file at
/// `executable`.
fn runs_this_core(pid: i32, executable: &Path) -> bool {
    runs_image(pid, executable) && runs_image(std::process::id() as i32, executable)
}

/// Where Google's Antigravity `.deb` installs: `/opt/Antigravity`, with the
/// app at `antigravity` and its runtime at `resources/bin/language_server`.
/// No other Linux package is published; an AppImage's mount is not
/// trusted, since its layout has not been verified.
const ANTIGRAVITY_INSTALL: &str = "/opt/Antigravity";

/// Where Google's CLI installer (`antigravity.google/cli/install.sh`) puts
/// `agy` by default, `~/.local/bin/agy`, or a system `bin` folder a package
/// or an administrator would use. Linux has no code signature to prove the
/// binary's origin, so a copy in any other folder (including one the
/// installer's `--dir` chose) is not trusted. As for Codex and Cursor, a
/// program already running as this user, which could replace the file, is
/// outside this proof's threat model.
pub fn in_agy_install(executable: &Path, home: Option<&Path>) -> bool {
    if executable
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return false;
    }
    executable == Path::new("/usr/bin/agy")
        || executable == Path::new("/usr/local/bin/agy")
        || home.is_some_and(|home| executable == home.join(".local/bin/agy"))
}

/// [`in_agy_install`], or one of its approved files named through its
/// folder resolved: the running image's path is always fully resolved, so
/// when `~/.local/bin` (or the home folder, or a system bin folder) is a
/// symlink, the installed `agy` runs under the folder's target. Only the
/// approved folders are resolved, never the file, so a symlinked `agy`
/// pointing elsewhere still does not count.
fn agy_location_trusted(executable: &Path, home: Option<PathBuf>) -> bool {
    if in_agy_install(executable, home.as_deref()) {
        return true;
    }
    if executable
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return false;
    }
    [
        Some(PathBuf::from("/usr/bin")),
        Some(PathBuf::from("/usr/local/bin")),
        home.map(|home| home.join(".local/bin")),
    ]
    .into_iter()
    .flatten()
    .filter_map(|folder| fs::canonicalize(folder).ok())
    .any(|folder| executable == folder.join("agy"))
}

pub fn in_antigravity_install(executable: &Path) -> bool {
    executable.starts_with(ANTIGRAVITY_INSTALL)
        && executable
            .components()
            .all(|part| !matches!(part, std::path::Component::ParentDir))
}

/// Where Cursor's Linux packages put it: the `.deb`/`.rpm` and snap roots,
/// or a mounted Cursor AppImage (a FUSE mount `/tmp/.mount_Cursor…` that
/// `mountinfo` lists). A user can mount their own FUSE file system there,
/// so the AppImage arm only keeps a copied binary in any other folder out.
/// That is accepted knowingly: a program already running as this user is
/// outside the editor route's threat model.
pub fn in_cursor_install(executable: &Path, mountinfo: &str) -> bool {
    const ROOTS: [&str; 5] = [
        "/usr/share/cursor",
        "/usr/lib/cursor",
        "/opt/cursor",
        "/opt/Cursor",
        "/snap/cursor",
    ];
    if ROOTS.iter().any(|root| executable.starts_with(root)) {
        return true;
    }
    mountinfo.lines().any(|line| {
        let Some((mount, fstype)) = line.split_once(" - ") else {
            return false;
        };
        let Some(point) = mount.split(' ').nth(4) else {
            return false;
        };
        let point = PathBuf::from(unescape_mount(point));
        fstype.starts_with("fuse")
            && point.parent() == Some(Path::new("/tmp"))
            && point
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(".mount_"))
                .is_some_and(|name| name.to_ascii_lowercase().starts_with("cursor"))
            && executable.starts_with(&point)
    })
}

/// Where Codex's Linux installers put it: a system `bin` folder or package
/// root (npm's global `node_modules/@openai`, `/opt`, Linuxbrew, Nix, snap),
/// or one of the folders under this user's home that Codex's own updater,
/// npm/npx, the usual Node version managers, mise, asdf, pnpm, Bun, Cargo or
/// `~/.local/bin` install to. A `codex` anywhere else (a project folder, a
/// temporary folder) is not trusted.
///
/// The home folders are this user's to write, so this keeps a stray or
/// copied `codex` out rather than proving the binary's origin; a caller's
/// thread is also proven by the writer lock that Codex holds
/// (`codex_process_vouches_for_thread`).
pub fn in_codex_install(executable: &Path, home: Option<&Path>, codex_home: Option<&Path>) -> bool {
    const SYSTEM: [&str; 9] = [
        "/usr/bin/codex",
        "/usr/local/bin/codex",
        "/usr/lib/node_modules/@openai/",
        "/usr/local/lib/node_modules/@openai/",
        "/opt/",
        "/home/linuxbrew/.linuxbrew/",
        "/nix/store/",
        "/snap/",
        "/var/lib/snapd/snap/",
    ];
    const HOME: [&str; 18] = [
        ".codex/packages/",
        ".codex/bin/codex",
        ".local/bin/codex",
        ".local/lib/node_modules/@openai/",
        ".local/share/mise/installs/",
        ".local/share/pnpm/",
        ".local/share/fnm/",
        ".fnm/",
        ".nvm/versions/node/",
        ".volta/tools/",
        ".npm-global/",
        ".npm/_npx/",
        ".bun/install/global/",
        ".asdf/installs/",
        ".cargo/bin/codex",
        ".linuxbrew/",
        ".nix-profile/",
        ".local/state/nix/profiles/",
    ];
    // Compared as text so a root like `/opt/` never matches `/optional`, and
    // a file root (`…/bin/codex`) only itself.
    let Some(path) = executable.to_str() else {
        return false;
    };
    if !executable.is_absolute()
        || executable
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return false;
    }
    let under = |root: &str| {
        if root.ends_with('/') {
            path.starts_with(root)
        } else {
            path == root
        }
    };
    if SYSTEM.iter().any(|root| under(root)) {
        return true;
    }
    // A custom `CODEX_HOME`: Codex's own managed packages and binary there.
    if let Some(codex_home) = codex_home
        .and_then(Path::to_str)
        .filter(|path| path.starts_with('/'))
    {
        let codex_home = codex_home.trim_end_matches('/');
        if under(&format!("{codex_home}/packages/")) || under(&format!("{codex_home}/bin/codex")) {
            return true;
        }
    }
    let Some(home) = home
        .and_then(Path::to_str)
        .filter(|home| home.starts_with('/'))
    else {
        return false;
    };
    let home = home.trim_end_matches('/');
    HOME.iter().any(|root| under(&format!("{home}/{root}")))
}

/// [`in_codex_install`] with `home` and `codex_home` canonicalised, as the
/// kernel's executable path is, so a home reached through a symlink still
/// matches. A relative `CODEX_HOME` names nothing.
fn codex_location_trusted(
    executable: &Path,
    home: Option<PathBuf>,
    codex_home: Option<PathBuf>,
) -> bool {
    let canonical = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
    // `~/.codex` itself may be a link elsewhere: its own packages and binary
    // are matched where it resolves to, as a custom `CODEX_HOME` is.
    let default_codex_home = home.as_ref().map(|home| canonical(home.join(".codex")));
    let home = home.map(canonical);
    let codex_home = codex_home.filter(|path| path.is_absolute()).map(canonical);
    in_codex_install(executable, home.as_deref(), codex_home.as_deref())
        || in_codex_install(executable, None, default_codex_home.as_deref())
}

/// Whether `executable` is a `codex` this user may trust: in a place Codex
/// installs to (`codex_location_trusted`, mise's installs, or the
/// `packages/` or `bin/codex` of a watched Codex home, which
/// `watched_homes` lists and is asked only when nothing else matched),
/// owned by root or this user and writable by no one else.
fn trusted_codex_at(executable: &Path, watched_homes: impl FnOnce() -> Vec<PathBuf>) -> bool {
    let uid = crate::relay::peer::current_uid();
    executable.file_name().is_some_and(|name| name == "codex")
        && (codex_location_trusted(
            executable,
            crate::relay::paths::home().ok(),
            std::env::var_os("CODEX_HOME").map(PathBuf::from),
        ) || crate::relay::paths::home().ok().is_some_and(|home| {
            in_mise_installs(
                executable,
                &crate::relay::codex::mise_data_dir(&|key| std::env::var(key).ok(), &home),
            )
        }) || watched_homes()
            .into_iter()
            .any(|home| codex_location_trusted(executable, None, Some(home))))
        && fs::metadata(executable)
            .is_ok_and(|m| (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0)
}

/// Whether `executable` is under mise's own `installs` folder in `data_dir`
/// (`MISE_DATA_DIR`, else `$XDG_DATA_HOME/mise`, else `~/.local/share/mise`;
/// `codex::mise_data_dir`), canonicalised: where Agent Relay finds a Codex
/// mise installed, so that Codex can also name its session.
fn in_mise_installs(executable: &Path, data_dir: &Path) -> bool {
    let installs = fs::canonicalize(data_dir.join("installs")).unwrap_or(data_dir.join("installs"));
    installs.is_absolute()
        && !executable
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        && executable.starts_with(&installs)
}

/// `mountinfo` writes a space, tab, newline and backslash as octal escapes.
fn unescape_mount(field: &str) -> String {
    field
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_path_requires_the_actual_stdin_device() {
        use std::{
            os::fd::FromRawFd,
            process::{Command, Stdio},
        };
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: both outputs are valid and the optional settings are null.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(rc, 0);
        // SAFETY: openpty returned two fresh descriptors, each adopted once.
        let (_master, slave) =
            unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
        let expected = fs::read_link(proc(std::process::id() as i32).join(format!(
            "fd/{slave_fd}",
            slave_fd = std::os::fd::AsRawFd::as_raw_fd(&slave)
        )))
        .unwrap();
        let query = |stdin: Stdio| {
            let mut child = Command::new("/bin/cat")
                .stdin(stdin)
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let result = SystemProcesses::default().terminal_path(child.id() as i32);
            let _ = child.kill();
            child.wait().unwrap();
            result
        };
        assert_eq!(query(slave.into()), Some(expected));
        assert_eq!(query(Stdio::piped()), None);
    }

    #[test]
    fn incomplete_descriptor_reads_are_distinct_from_an_empty_scan() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().unwrap();
        let fd_dir = temporary.path().join("fd");
        let scan = || scan_descriptor_files(&fd_dir, |fd| fs::read_link(fd), || true);
        assert!(matches!(scan(), Err(OpenFilesError::Unavailable)));

        fs::create_dir(&fd_dir).unwrap();
        assert!(scan().unwrap().is_empty());
        symlink("socket:[123]", fd_dir.join("1")).unwrap();
        assert!(scan().unwrap().is_empty());

        let path = temporary.path().join("held.lock");
        fs::File::create(&path).unwrap();
        symlink(&path, fd_dir.join("2")).unwrap();
        let files = scan().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, path);

        let unreadable = fd_dir.join("1");
        assert!(matches!(
            scan_descriptor_files(
                &fd_dir,
                |fd| {
                    if fd == unreadable {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    fs::read_link(fd)
                },
                || true,
            ),
            Err(OpenFilesError::Unavailable)
        ));

        fs::File::create(fd_dir.join("3")).unwrap();
        assert!(matches!(scan(), Err(OpenFilesError::Unavailable)));
        assert_eq!(
            descriptor_files(&fd_dir, |fd| fs::read_link(fd))
                .unwrap()
                .flatten()
                .count(),
            1
        );
    }

    #[test]
    fn a_closed_descriptor_leaves_other_locks_visible_to_the_strict_scan() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().unwrap();
        let fd_dir = temporary.path().join("fd");
        fs::create_dir(&fd_dir).unwrap();
        let lock_dir = temporary.path().join("thread-writer-locks");
        fs::create_dir(&lock_dir).unwrap();
        let lock = lock_dir.join("11111111-2222-3333-4444-555555555555.lock");
        fs::File::create(&lock).unwrap();
        symlink(&lock, fd_dir.join("1")).unwrap();

        let closed = fd_dir.join("2");
        for is_current in [true, false] {
            symlink("socket:[123]", &closed).unwrap();
            let files = scan_descriptor_files(
                &fd_dir,
                |fd| {
                    if fd == closed {
                        // The iterator has yielded this entry. Close it
                        // before the lookup so read_link reports NotFound.
                        fs::remove_file(fd)?;
                    }
                    fs::read_link(fd)
                },
                || is_current,
            );
            assert!(
                !closed.is_symlink(),
                "the scan attempted the closed descriptor"
            );
            if is_current {
                let files = files.unwrap();
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].path, lock);
            } else {
                assert!(matches!(files, Err(OpenFilesError::Unavailable)));
            }
        }
    }

    #[test]
    fn agy_is_trusted_only_where_its_installer_or_a_system_bin_puts_it() {
        let home = Path::new("/home/me");
        assert!(in_agy_install(
            Path::new("/home/me/.local/bin/agy"),
            Some(home)
        ));
        assert!(in_agy_install(Path::new("/usr/local/bin/agy"), None));
        assert!(in_agy_install(Path::new("/usr/bin/agy"), None));
        for path in [
            "/home/me/.local/bin/agy-copy",
            "/home/me/project/agy",
            "/home/me/.local/bin/../bin/agy",
            "/tmp/agy",
            "/home/other/.local/bin/agy",
        ] {
            assert!(!in_agy_install(Path::new(path), Some(home)), "{path}");
        }
        let root = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(root.path()).unwrap().join("real");
        fs::create_dir_all(real.join(".local/bin")).unwrap();
        let link = root.path().join("home-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(agy_location_trusted(
            &real.join(".local/bin/agy"),
            Some(link)
        ));

        // `~/.local/bin` itself linked elsewhere: the installed `agy` runs
        // under the link's target.
        let home = fs::canonicalize(root.path()).unwrap().join("linked-bin");
        let tools = home.join("tools/bin");
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(home.join(".local")).unwrap();
        std::os::unix::fs::symlink(&tools, home.join(".local/bin")).unwrap();
        assert!(agy_location_trusted(&tools.join("agy"), Some(home.clone())));
        // Only the approved folder is resolved: any other file in the
        // target, or a path with `..`, still does not count.
        assert!(!agy_location_trusted(
            &tools.join("agy-copy"),
            Some(home.clone())
        ));
        assert!(!agy_location_trusted(&tools.join("../bin/agy"), Some(home)));
    }

    #[test]
    fn a_home_or_codex_home_reached_through_a_symlink_still_matches() {
        let root = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(root.path()).unwrap().join("real");
        let bin = real.join(".cargo/bin");
        fs::create_dir_all(&bin).unwrap();
        let codex = bin.join("codex");
        fs::write(&codex, "").unwrap();
        let link = root.path().join("home-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(!in_codex_install(&codex, Some(&link), None));
        assert!(codex_location_trusted(&codex, Some(link.clone()), None));
        let packaged = real.join("custom/packages/standalone/bin");
        fs::create_dir_all(&packaged).unwrap();
        let managed = packaged.join("codex");
        fs::write(&managed, "").unwrap();
        let custom_link = root.path().join("codex-home-link");
        std::os::unix::fs::symlink(real.join("custom"), &custom_link).unwrap();
        assert!(codex_location_trusted(&managed, None, Some(custom_link)));
        assert!(!codex_location_trusted(
            &managed,
            None,
            Some(PathBuf::from("custom"))
        ));
    }

    #[test]
    fn a_codex_under_a_custom_mise_data_dir_matches() {
        let root = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root.path()).unwrap();
        let data = root.join("mise-data");
        let bin = data.join("installs/npm-openai-codex/0.171.0/bin");
        fs::create_dir_all(&bin).unwrap();
        assert!(in_mise_installs(&bin.join("codex"), &data));
        assert!(!in_mise_installs(&root.join("elsewhere/codex"), &data));
        assert!(!in_mise_installs(&data.join("shims/codex"), &data));
    }

    #[test]
    fn a_dot_codex_that_links_elsewhere_still_matches() {
        let root = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root.path()).unwrap();
        let home = root.join("home");
        let data = root.join("codex-data/packages/app-server-daemon/releases/1/bin");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&data).unwrap();
        let codex = data.join("codex");
        fs::write(&codex, "").unwrap();
        std::os::unix::fs::symlink(root.join("codex-data"), home.join(".codex")).unwrap();
        assert!(codex_location_trusted(&codex, Some(home.clone()), None));
        // Only its packages and binary, not anything under it.
        let other = root.join("codex-data/sessions");
        fs::create_dir_all(&other).unwrap();
        let stray = other.join("codex");
        fs::write(&stray, "").unwrap();
        assert!(!codex_location_trusted(&stray, Some(home), None));
    }

    #[test]
    fn antigravity_is_trusted_only_in_its_deb_install_folder() {
        for trusted in [
            "/opt/Antigravity/antigravity",
            "/opt/Antigravity/resources/bin/language_server",
        ] {
            assert!(in_antigravity_install(Path::new(trusted)), "{trusted}");
        }
        for untrusted in [
            "/opt/antigravity/antigravity",
            "/opt/AntigravityX/antigravity",
            "/opt/Antigravity/../tmp/language_server",
            "/tmp/.mount_AntigrXYZ/resources/bin/language_server",
            "/home/me/Antigravity/antigravity",
        ] {
            assert!(!in_antigravity_install(Path::new(untrusted)), "{untrusted}");
        }
        // A file this process can write is never a trusted install.
        let table = SystemProcesses::default();
        let me = std::process::id() as i32;
        assert!(!table.is_trusted_antigravity(me, &std::env::current_exe().unwrap()));
        assert!(!table.is_trusted_antigravity_bundle(Path::new("/opt/AntigravityX")));
    }

    #[test]
    fn codex_is_trusted_only_where_its_installers_put_it() {
        let home = Some(Path::new("/home/me"));
        for trusted in [
            "/usr/bin/codex",
            "/usr/local/bin/codex",
            "/usr/lib/node_modules/@openai/codex/vendor/x86_64-unknown-linux-musl/codex/codex",
            "/opt/codex/bin/codex",
            "/home/me/.codex/packages/app-server-daemon/releases/0.171.0-x86_64-unknown-linux-musl/bin/codex",
            "/home/me/.local/share/mise/installs/codex/0.154.0/bin/codex",
            "/home/me/.nvm/versions/node/v22.1.0/lib/node_modules/@openai/codex/vendor/x/codex/codex",
            "/home/me/.npm/_npx/0123abcd/node_modules/@openai/codex/vendor/x/codex/codex",
            "/home/me/.cargo/bin/codex",
            "/home/me/.local/bin/codex",
        ] {
            assert!(in_codex_install(Path::new(trusted), home, None), "{trusted}");
        }
        for untrusted in [
            "/tmp/codex",
            "/tmp/x/node_modules/@openai/codex/codex",
            "/dev/shm/codex",
            "/home/me/codex",
            "/home/me/project/codex",
            "/home/me/.local/bin/sub/codex",
            "/home/me/.cargo/bin/codex/codex",
            "/home/other/.cargo/bin/codex",
            "/optional/codex",
            "/usr/bin/../../tmp/codex",
            "codex",
        ] {
            assert!(
                !in_codex_install(Path::new(untrusted), home, None),
                "{untrusted}"
            );
        }
        // Without a home, only the system folders.
        assert!(in_codex_install(
            Path::new("/usr/local/bin/codex"),
            None,
            None
        ));
        assert!(!in_codex_install(
            Path::new("/home/me/.cargo/bin/codex"),
            None,
            None
        ));
        assert!(!in_codex_install(
            Path::new("/home/me/.cargo/bin/codex"),
            Some(Path::new("relative")),
            None
        ));
        // A custom CODEX_HOME's own packages and binary, and nothing else
        // there.
        let custom = Some(Path::new("/srv/codex-home"));
        assert!(in_codex_install(
            Path::new("/srv/codex-home/packages/app-server-daemon/releases/1/bin/codex"),
            None,
            custom
        ));
        assert!(in_codex_install(
            Path::new("/srv/codex-home/bin/codex"),
            None,
            custom
        ));
        assert!(!in_codex_install(
            Path::new("/srv/codex-home/sessions/codex"),
            None,
            custom
        ));
        assert!(!in_codex_install(
            Path::new("/srv/codex-home/packages/app-server-daemon/releases/1/bin/codex"),
            None,
            Some(Path::new("relative"))
        ));
    }

    /// A Codex installed or updated into another watched home
    /// (`~/.codex-2/packages/…`) is trusted; one under a home learned only
    /// from a running process's `CODEX_HOME`, in an unrelated folder, or
    /// writable by others is not.
    #[test]
    fn codex_under_a_watched_home_is_trusted_but_not_one_only_a_process_named() {
        use crate::relay::codex_dirs::{CodexHomes, FILE};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let default = root.join(".codex");
        fs::create_dir(&default).unwrap();
        let install = |home: &Path, mode: u32| {
            let bin = home.join("packages/standalone/releases/1/bin");
            fs::create_dir_all(&bin).unwrap();
            fs::write(home.join("auth.json"), "{}").unwrap();
            let codex = bin.join("codex");
            fs::write(&codex, "").unwrap();
            fs::set_permissions(&codex, fs::Permissions::from_mode(mode)).unwrap();
            codex
        };
        let sibling = install(&root.join(".codex-2"), 0o755);
        let running_home = root.join("running");
        let running = install(&running_home, 0o755);
        let unrelated = install(&root.join("elsewhere"), 0o755);
        let open = install(&root.join(".codex-open"), 0o777);
        let homes = CodexHomes::at(Some(root.join("relay").join(FILE)), Vec::new());
        homes.record_running(std::slice::from_ref(&running_home));
        let watched = || homes.install_homes(&default);
        assert!(trusted_codex_at(&sibling, watched));
        assert!(!trusted_codex_at(&running, watched));
        assert!(!trusted_codex_at(&unrelated, watched));
        assert!(!trusted_codex_at(&open, watched));
        // Added in Settings, the same folder is trusted.
        homes
            .set_added(&[running_home.display().to_string()], &root)
            .unwrap();
        assert!(trusted_codex_at(&running, || homes.install_homes(&default)));
        // Only a program named `codex`, and no `..` way in.
        let renamed = sibling.with_file_name("codex-copy");
        fs::copy(&sibling, &renamed).unwrap();
        assert!(!trusted_codex_at(&renamed, watched));
        let dotted = root.join(".codex-2/packages/../packages/standalone/releases/1/bin/codex");
        assert!(!trusted_codex_at(&dotted, watched));
    }

    #[test]
    fn cursor_is_trusted_only_where_its_packages_install_it() {
        let appimage = "812 30 0:77 / /tmp/.mount_CursorAb12Cd ro,nosuid,nodev - fuse.Cursor-1.7.0-x86_64.AppImage Cursor-1.7.0-x86_64.AppImage ro\n\
                        813 30 0:78 / /tmp/.mount_sleepXy ro - fuse.sleep sleep ro\n\
                        814 30 8:1 / /tmp/.mount_Cursorfake rw - ext4 /dev/sda1 rw\n";
        assert!(in_cursor_install(Path::new("/usr/share/cursor/cursor"), ""));
        assert!(in_cursor_install(Path::new("/opt/Cursor/cursor"), ""));
        assert!(in_cursor_install(
            Path::new("/tmp/.mount_CursorAb12Cd/usr/share/cursor/cursor"),
            appimage
        ));
        assert!(!in_cursor_install(Path::new("/tmp/cursor"), appimage));
        assert!(!in_cursor_install(
            Path::new("/home/me/bin/cursor"),
            appimage
        ));
        assert!(!in_cursor_install(
            Path::new("/usr/share/cursorfake/cursor"),
            ""
        ));
        // Not a Cursor AppImage, not a FUSE mount, or not mounted at all.
        assert!(!in_cursor_install(
            Path::new("/tmp/.mount_sleepXy/cursor"),
            appimage
        ));
        assert!(!in_cursor_install(
            Path::new("/tmp/.mount_Cursorfake/cursor"),
            appimage
        ));
        assert!(!in_cursor_install(
            Path::new("/tmp/.mount_CursorZz/cursor"),
            appimage
        ));
    }
}
