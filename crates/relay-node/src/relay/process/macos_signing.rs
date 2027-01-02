//! macOS code-signature checks for the process table, cached per file.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// One file's identity: replacing or changing the file changes it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

fn identity(path: &Path) -> Option<Identity> {
    let m = std::fs::metadata(path).ok()?;
    Some(Identity {
        device: m.dev(),
        inode: m.ino(),
        mtime: (m.mtime(), m.mtime_nsec()),
        ctime: (m.ctime(), m.ctime_nsec()),
    })
}

/// Code-signature validation is slow; its result is kept while the path
/// names the same unchanged file, and a whole bundle's while every file in
/// it is unchanged.
#[derive(Default)]
pub struct SignatureCache(super::signature_cache::Cache<Identity>, BundleCache);

impl SignatureCache {
    pub(super) fn trusted(&self, path: &Path) -> bool {
        self.0.trusted(path, identity, verify_codex_signature)
    }

    pub(super) fn trusted_vscode(&self, path: &Path) -> bool {
        installed_app_file(path) && self.0.trusted(path, identity, verify_vscode_signature)
    }

    pub(super) fn trusted_copilot(&self, path: &Path) -> bool {
        let uid = crate::relay::peer::current_uid();
        std::fs::metadata(path)
            .is_ok_and(|m| (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0)
            && self
                .0
                .trusted(path, identity, |path| verify_signature(path, GITHUB))
    }

    /// Cursor's own: an installed app file (`installed_app_file`) validly
    /// signed by Cursor's developer.
    pub(super) fn trusted_cursor(&self, path: &Path) -> bool {
        installed_app_file(path) && self.0.trusted(path, identity, verify_cursor_signature)
    }

    /// Google's `agy` CLI: validly signed by Google (team `EQHXZ8M8AV`) as
    /// its `cli` code, owned by root or this user and writable by no one
    /// else. Google's installer puts it in `~/.local/bin` (or the folder
    /// `--dir` names), never an app folder, so the signature alone vouches
    /// for its origin; the identifier keeps Google's other signed programs
    /// out. Keep this cache apart from the desktop's: one caches by path.
    pub(super) fn trusted_antigravity_cli(&self, path: &Path) -> bool {
        let uid = crate::relay::peer::current_uid();
        std::fs::metadata(path)
            .is_ok_and(|m| m.is_file() && (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0)
            && self
                .0
                .trusted(path, identity, |p| verify_signature(p, GOOGLE_CLI))
    }

    /// Aside's daemon: validly signed by Aside's developer as that daemon,
    /// owned by root or this user and writable by no one else. Aside unpacks
    /// it under `~/Library/Application Support`, never an app folder; the
    /// caller checks that path (`relay::aside`).
    pub(super) fn trusted_aside(&self, path: &Path) -> bool {
        let uid = crate::relay::peer::current_uid();
        std::fs::metadata(path)
            .is_ok_and(|m| m.is_file() && (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0)
            && self
                .0
                .trusted(path, identity, |p| verify_signature(p, ASIDE_DAEMON))
    }

    /// Google Antigravity: an installed app file validly signed by Google
    /// (team `EQHXZ8M8AV`).
    pub(super) fn trusted_antigravity(&self, path: &Path) -> bool {
        installed_app_file(path)
            && self
                .0
                .trusted(path, identity, |p| verify_signature(p, GOOGLE))
    }

    /// The whole Antigravity app at `bundle`, its sealed resources included.
    pub(super) fn trusted_antigravity_bundle(&self, bundle: &Path) -> bool {
        self.1.trusted(bundle, trusted_antigravity_bundle)
    }
}

/// Whether `path` sits where an installed app does: under `/Applications`
/// or `~/Applications` (the home Agent Relay keeps this user's files in),
/// owned by root or this user and writable by no one else. A signed copy of
/// Cursor's helper anywhere else is not Cursor's install.
fn installed_app_file(path: &Path) -> bool {
    let uid = crate::relay::peer::current_uid();
    let rooted = path.starts_with("/Applications")
        || crate::relay::paths::home()
            .is_ok_and(|home| path.starts_with(home.join("Applications")));
    rooted
        && std::fs::metadata(path)
            .is_ok_and(|m| (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0)
}

/// OpenAI's Codex: identifier `codex`, team `2DC432GLL2`, strictly
/// valid.
fn verify_codex_signature(path: &Path) -> bool {
    verify_signature(
        path,
        "anchor apple generic and identifier \"codex\" and certificate leaf[subject.OU] = \"2DC432GLL2\"",
    )
}

/// Cursor (Anysphere): team `VDXQ22DGB9`, strictly valid. Its helpers
/// keep Electron's identifiers, so the team alone names it.
fn verify_cursor_signature(path: &Path) -> bool {
    verify_signature(
        path,
        "anchor apple generic and certificate leaf[subject.OU] = \"VDXQ22DGB9\"",
    )
}

fn verify_vscode_signature(path: &Path) -> bool {
    verify_signature(
        path,
        "anchor apple generic and certificate leaf[subject.OU] = \"UBF8T346G9\"",
    )
}

fn verify_signature(path: &Path, requirement: &str) -> bool {
    use security_framework::os::macos::code_signing::{Flags, SecRequirement, SecStaticCode};
    let Some(url) = core_foundation_url(path) else {
        return false;
    };
    let Ok(code) = SecStaticCode::from_path(&url, Flags::NONE) else {
        return false;
    };
    let Ok(requirement) = requirement.parse::<SecRequirement>() else {
        return false;
    };
    code.check_validity(Flags::STRICT_VALIDATE, &requirement)
        .is_ok()
}

fn core_foundation_url(path: &Path) -> Option<core_foundation::url::CFURL> {
    core_foundation::url::CFURL::from_path(path, false)
}

const MICROSOFT: &str = "anchor apple generic and certificate leaf[subject.OU] = \"UBF8T346G9\"";
const GITHUB: &str = "anchor apple generic and certificate leaf[subject.OU] = \"VEKTX9H2N7\"";
const GOOGLE: &str = "anchor apple generic and certificate leaf[subject.OU] = \"EQHXZ8M8AV\"";
/// The `agy` CLI's designated requirement, less Apple's Developer ID
/// certificate-extension clauses that `anchor apple generic` with the team
/// already implies.
const GOOGLE_CLI: &str =
    "anchor apple generic and identifier \"cli\" and certificate leaf[subject.OU] = \"EQHXZ8M8AV\"";

const ASIDE_DAEMON: &str =
    "anchor apple generic and identifier \"at.studio.AsideBrowser.daemon\" and certificate leaf[subject.OU] = \"8CPD4K4TBB\"";

/// Bind the daemon's validation to the live process.
pub(super) fn trusted_aside_process(pid: i32) -> bool {
    trusted_process(pid, ASIDE_DAEMON)
}

pub(super) fn trusted_antigravity_process(pid: i32) -> bool {
    trusted_process(pid, GOOGLE)
}

/// Bind the CLI's validation to the live process, not a signed file that
/// replaced its path.
pub(super) fn trusted_antigravity_cli_process(pid: i32) -> bool {
    trusted_process(pid, GOOGLE_CLI)
}

fn trusted_antigravity_bundle(bundle: &Path) -> bool {
    trusted_bundle(bundle, GOOGLE, "com.google.antigravity")
}

pub(super) fn trusted_copilot_process(pid: i32) -> bool {
    trusted_process(pid, GITHUB)
}

pub(super) fn trusted_copilot_bundle(bundle: &Path) -> bool {
    trusted_bundle(bundle, GITHUB, "com.github.githubapp")
}

/// Keep the checked bundle and main executable fixed across live-process and
/// sealed-resource validation. The caller also re-reads the kernel image path:
/// macOS updates that path when a running application's bundle is renamed.
pub(super) fn stable_copilot_bundle(
    bundle: &Path,
    executable: &Path,
    verify: impl FnOnce() -> bool,
) -> bool {
    let (Some(bundle_before), Some(image_before)) = (identity(bundle), identity(executable)) else {
        return false;
    };
    verify()
        && identity(bundle) == Some(bundle_before)
        && identity(executable) == Some(image_before)
}

/// Bind validation to the live process, not a signed file replacing its path.
pub(super) fn trusted_vscode_process(pid: i32) -> bool {
    trusted_process(pid, MICROSOFT)
}

fn trusted_process(pid: i32, requirement: &str) -> bool {
    use security_framework::os::macos::code_signing::{
        Flags, GuestAttributes, SecCode, SecRequirement,
    };
    let Ok(requirement) = requirement.parse::<SecRequirement>() else {
        return false;
    };
    let mut attributes = GuestAttributes::new();
    attributes.set_pid(pid);
    SecCode::copy_guest_with_attribues(None, &attributes, Flags::NONE)
        .and_then(|code| code.check_validity(Flags::STRICT_VALIDATE, &requirement))
        .is_ok()
}

/// Check sealed application resources as well as the runtime executable. This
/// intentionally bypasses the executable cache: resources have separate inodes.
/// `BundleCache` keeps a verdict by every one of those inodes instead.
pub(super) fn trusted_vscode_bundle(bundle: &Path) -> bool {
    trusted_bundle(bundle, MICROSOFT, "com.microsoft.VSCode")
}

fn trusted_bundle(bundle: &Path, signer: &str, identifier: &str) -> bool {
    use security_framework::os::macos::code_signing::{Flags, SecRequirement, SecStaticCode};
    if !installed_app_file(bundle) {
        return false;
    }
    let Some(url) = core_foundation::url::CFURL::from_path(bundle, true) else {
        return false;
    };
    let Ok(code) = SecStaticCode::from_path(&url, Flags::NONE) else {
        return false;
    };
    let Ok(requirement) =
        format!("{signer} and identifier \"{identifier}\"").parse::<SecRequirement>()
    else {
        return false;
    };
    code.check_validity(
        Flags::STRICT_VALIDATE | Flags::CHECK_NESTED_CODE | Flags::CHECK_ALL_ARCHITECTURES,
        &requirement,
    )
    .is_ok()
}

/// Every file of one bundle as the filesystem has it now: a digest of each
/// entry's path, kind, inode, size and change times. Adding, removing,
/// replacing or rewriting anything in the bundle changes it; only reading the
/// bundle does not.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Seal([u8; 32]);

/// What a seal records of one entry, never following a link.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp([u64; 4], [i64; 4]);

impl Stamp {
    fn of(m: &std::fs::Metadata) -> Self {
        Self(
            [m.dev(), m.ino(), u64::from(m.mode()), m.size()],
            [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()],
        )
    }
}

/// A sealed bundle with every entry the seal covers, the bundle's own folder
/// included.
struct Sealed {
    seal: Seal,
    entries: Vec<(PathBuf, Stamp)>,
    /// Whether every entry last changed well before the walk began.
    settled: bool,
}

impl Sealed {
    /// Whether a new walk would give this seal again. Adding, removing or
    /// renaming an entry changes the folder that holds it, and every folder
    /// is an entry here, so entries that all stand as recorded are all there
    /// is. Unlike the walk, this opens no folder.
    ///
    /// That needs a later change to move the folder's change time, which a
    /// volume keeping whole seconds does not do for a change in the second
    /// already recorded. So only a `settled` walk is kept (`BundleCache`).
    fn holds(&self) -> bool {
        // The first entry is the bundle itself, which the walk follows a
        // link to; no other entry is followed.
        self.entries
            .iter()
            .enumerate()
            .all(|(index, (path, stamp))| {
                let now = match index {
                    0 => std::fs::metadata(path),
                    _ => std::fs::symlink_metadata(path),
                };
                now.is_ok_and(|m| Stamp::of(&m) == *stamp)
            })
    }
}

/// More entries than any app bundle holds. A folder past it has no seal, and
/// its signature is verified every time.
const SEAL_ENTRIES: usize = 200_000;

/// How long after an entry's last change a walk of it is not kept.
const UNSETTLED_SECONDS: i64 = 3;

/// How many bundles' walks are kept at once. One holds a path for every
/// entry of its bundle, and a computer has an install or two.
const KEPT_WALKS: usize = 4;

#[cfg(test)]
fn seal(bundle: &Path) -> Option<Seal> {
    walk(bundle, UNSETTLED_SECONDS).map(|sealed| sealed.seal)
}

/// The seal of `bundle` with its entries, or none when any of it cannot be
/// read. Links are recorded, never followed, so the walk stays inside the
/// bundle.
fn walk(bundle: &Path, unsettled_seconds: i64) -> Option<Sealed> {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    // A change time this close to the walk, or after it, may be given again
    // to a later change: some volumes keep whole seconds, a few two.
    let settled_before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_secs() as i64)
        - unsettled_seconds;
    let mut settled = true;
    let mut digest = Sha256::new();
    let mut entries = Vec::new();
    let mut record = |path: PathBuf, m: &std::fs::Metadata| {
        let name = path.strip_prefix(bundle).ok()?.as_os_str().as_bytes();
        let stamp = Stamp::of(m);
        settled &= m.ctime() < settled_before;
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name);
        for field in stamp.0 {
            digest.update(field.to_le_bytes());
        }
        for field in stamp.1 {
            digest.update(field.to_le_bytes());
        }
        entries.push((path, stamp));
        Some(())
    };
    let root = std::fs::metadata(bundle).ok()?;
    if !root.is_dir() {
        return None;
    }
    record(bundle.to_path_buf(), &root)?;
    let mut count = 0;
    let mut folders = vec![bundle.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let mut found = std::fs::read_dir(&folder)
            .ok()?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        // The order a folder lists its entries in is not part of its state.
        found.sort();
        count += found.len();
        if count > SEAL_ENTRIES {
            return None;
        }
        for path in found {
            let m = std::fs::symlink_metadata(&path).ok()?;
            if m.is_dir() {
                folders.push(path.clone());
            }
            record(path, &m)?;
        }
    }
    Some(Sealed {
        seal: Seal(digest.finalize().into()),
        entries,
        settled,
    })
}

/// Verifying a whole bundle hashes every file in it: about 0.3 seconds for an
/// app of a few hundred megabytes. Its verdict is kept while the bundle's
/// files stay as they were (`Seal`), and for no longer than a single file's.
///
/// Sealing a bundle opens every folder in it, which is most of what a seal
/// costs, and a caller asks several times a second. So the last walk of each
/// bundle is kept, and its seal is given again while its entries hold. A
/// bundle changed in the last few seconds is walked each time until it
/// settles.
struct BundleCache {
    verdicts: super::signature_cache::Cache<Seal>,
    walks: std::sync::Mutex<std::collections::HashMap<PathBuf, Kept>>,
    unsettled_seconds: i64,
}

/// One bundle's last walk, and when its seal was last given.
struct Kept {
    sealed: std::sync::Arc<Sealed>,
    used: std::time::Instant,
}

impl Default for BundleCache {
    fn default() -> Self {
        Self::unsettled_for(UNSETTLED_SECONDS)
    }
}

impl BundleCache {
    fn unsettled_for(unsettled_seconds: i64) -> Self {
        Self {
            verdicts: Default::default(),
            walks: Default::default(),
            unsettled_seconds,
        }
    }

    fn trusted(&self, bundle: &Path, verify: impl Fn(&Path) -> bool) -> bool {
        self.verdicts.trusted(bundle, |bundle| self.seal(bundle), &verify)
            // A bundle that cannot be sealed is verified each time, as before.
            || (self.seal(bundle).is_none() && verify(bundle))
    }

    fn seal(&self, bundle: &Path) -> Option<Seal> {
        let walks = || self.walks.lock().unwrap_or_else(|p| p.into_inner());
        let last = walks().get(bundle).map(|kept| kept.sealed.clone());
        if let Some(last) = last.filter(|last| last.holds()) {
            if let Some(kept) = walks().get_mut(bundle) {
                kept.used = std::time::Instant::now();
            }
            return Some(last.seal);
        }
        let sealed = walk(bundle, self.unsettled_seconds);
        let seal = sealed.as_ref().map(|sealed| sealed.seal);
        let mut walks = walks();
        walks.remove(bundle);
        if let Some(sealed) = sealed.filter(|sealed| sealed.settled) {
            // Room is made by the one walk used longest ago, so a bundle
            // seen once does not cost the ones in use their walks.
            if walks.len() >= KEPT_WALKS {
                let oldest = walks.iter().min_by_key(|(_, kept)| kept.used);
                if let Some(oldest) = oldest.map(|(path, _)| path.clone()) {
                    walks.remove(&oldest);
                }
            }
            let used = std::time::Instant::now();
            let sealed = sealed.into();
            walks.insert(bundle.to_path_buf(), Kept { sealed, used });
        }
        seal
    }
}

/// The helper is a copy of this program. Validate both live code objects
/// against this program's designated requirement; a matching basename or an
/// unrelated signed executable is insufficient.
pub(super) fn trusted_relay_helper(pid: i32) -> bool {
    static REQUIREMENT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    REQUIREMENT
        .get_or_init(own_requirement)
        .as_deref()
        .is_some_and(|r| trusted_process(pid, r))
}

fn own_requirement() -> Option<String> {
    use core_foundation::base::{CFTypeRef, TCFType};
    use core_foundation::string::{CFString, CFStringRef};
    use security_framework::os::macos::code_signing::{Flags, SecCode, SecRequirement};

    // security-framework 3 does not yet wrap these public Security APIs. Ask
    // the running code object for its requirement rather than parsing codesign
    // output from an executable path (which can have changed since launch).
    #[link(name = "Security", kind = "framework")]
    extern "C" {
        fn SecCodeCopyDesignatedRequirement(
            code: CFTypeRef,
            flags: u32,
            requirement: *mut CFTypeRef,
        ) -> i32;
        fn SecRequirementCopyString(
            requirement: CFTypeRef,
            flags: u32,
            text: *mut CFStringRef,
        ) -> i32;
    }

    let code = SecCode::for_self(Flags::NONE).ok()?;
    let mut raw = std::ptr::null();
    // SAFETY: code is a live SecCode object; raw is an initialized out-pointer.
    // The Copy API returns an owned requirement, adopted below only on success.
    if unsafe { SecCodeCopyDesignatedRequirement(code.as_CFTypeRef(), 0, &mut raw) } != 0
        || raw.is_null()
    {
        return None;
    }
    let requirement = unsafe { SecRequirement::wrap_under_create_rule(raw as _) };
    code.check_validity(Flags::STRICT_VALIDATE, &requirement)
        .ok()?;
    let mut text = std::ptr::null();
    // SAFETY: requirement is a valid owned object; text receives a retained
    // CFString and is adopted only after a successful non-null return.
    if unsafe { SecRequirementCopyString(requirement.as_CFTypeRef(), 0, &mut text) } != 0
        || text.is_null()
    {
        return None;
    }
    Some(unsafe { CFString::wrap_under_create_rule(text) }.to_string())
}

#[cfg(test)]
#[test]
fn the_running_helper_can_derive_and_validate_its_own_designated_requirement() {
    // arm64 test binaries are normally ad-hoc signed by the linker; an
    // unsigned x86_64 test binary must remain unavailable, rather than making
    // the test suite depend on an installed signing identity.
    let signed = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(std::env::current_exe().unwrap())
        .output()
        .unwrap()
        .status
        .success();
    assert_eq!(own_requirement().is_some(), signed);
    assert_eq!(trusted_relay_helper(std::process::id() as i32), signed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn copilot_host_binding_rejects_bundle_or_image_replacement_during_validation() {
        for replace_bundle in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("GitHub Copilot.app");
            let executable = bundle.join("Contents/MacOS/github");
            std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
            std::fs::write(&executable, b"fixture image").unwrap();
            assert!(stable_copilot_bundle(&bundle, &executable, || true));
            assert!(!stable_copilot_bundle(&bundle, &executable, || {
                if replace_bundle {
                    std::fs::rename(&bundle, temp.path().join("previous.app")).unwrap();
                    std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
                } else {
                    std::fs::rename(&executable, executable.with_extension("previous")).unwrap();
                }
                std::fs::write(&executable, b"fixture image").unwrap();
                true
            }));
        }
    }

    #[test]
    fn copilot_host_binding_rejects_a_renamed_bundle_restored_before_return() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("GitHub Copilot.app");
        let executable = bundle.join("Contents/MacOS/github");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"fixture image").unwrap();
        assert!(!stable_copilot_bundle(&bundle, &executable, || {
            let moved = temp.path().join("previous.app");
            std::fs::rename(&bundle, &moved).unwrap();
            std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
            std::fs::write(&executable, b"replacement image").unwrap();
            std::fs::remove_dir_all(&bundle).unwrap();
            std::fs::rename(&moved, &bundle).unwrap();
            true
        }));
    }

    fn fixture_bundle() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("Antigravity.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(bundle.join("Contents/Resources/app")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/Antigravity"), b"image").unwrap();
        std::fs::write(bundle.join("Contents/Resources/app/main.js"), b"main").unwrap();
        (temp, bundle)
    }

    #[test]
    fn a_bundle_seal_holds_while_its_files_do_and_changes_with_any_of_them() {
        let (_temp, bundle) = fixture_bundle();
        let resource = bundle.join("Contents/Resources/app/main.js");
        let sealed = seal(&bundle).unwrap();
        // Reading the bundle is not a change to it.
        std::fs::read(&resource).unwrap();
        assert!(seal(&bundle) == Some(sealed));

        // Rewritten in place, at the same length.
        std::fs::write(&resource, b"evil").unwrap();
        let rewritten = seal(&bundle).unwrap();
        assert!(rewritten != sealed);

        // Replaced by another file with the same bytes.
        let other = bundle.join("Contents/Resources/app/other.js");
        std::fs::write(&other, b"evil").unwrap();
        std::fs::rename(&other, &resource).unwrap();
        let replaced = seal(&bundle).unwrap();
        assert!(replaced != rewritten);

        // A file added, then a link added beside it.
        std::fs::write(bundle.join("Contents/Resources/extra"), b"").unwrap();
        let added = seal(&bundle).unwrap();
        assert!(added != replaced);
        std::os::unix::fs::symlink("/etc", bundle.join("Contents/Resources/link")).unwrap();
        assert!(seal(&bundle).unwrap() != added);
    }

    #[test]
    fn a_kept_walk_gives_the_seal_a_new_walk_would_after_any_change() {
        let (temp, bundle) = fixture_bundle();
        let cache = settled_cache();
        let app = bundle.join("Contents/Resources/app");
        let changes: [&dyn Fn(); 9] = [
            &|| drop(std::fs::read(app.join("main.js")).unwrap()),
            &|| std::fs::write(app.join("main.js"), b"evil").unwrap(),
            &|| std::fs::write(app.join("added.js"), b"").unwrap(),
            &|| std::fs::rename(app.join("added.js"), app.join("moved.js")).unwrap(),
            &|| std::fs::remove_file(app.join("moved.js")).unwrap(),
            &|| std::fs::create_dir(app.join("deep")).unwrap(),
            &|| std::os::unix::fs::symlink("/etc", app.join("deep/link")).unwrap(),
            &|| {
                let mode = std::fs::Permissions::from_mode(0o700);
                std::fs::set_permissions(app.join("deep"), mode).unwrap()
            },
            // The whole bundle replaced by another at the same path.
            &|| {
                std::fs::rename(&bundle, temp.path().join("previous.app")).unwrap();
                std::fs::create_dir_all(&app).unwrap();
                std::fs::write(app.join("main.js"), b"evil").unwrap();
            },
        ];
        let mut seals = vec![cache.seal(&bundle).unwrap()];
        for change in changes {
            change();
            let kept = cache.seal(&bundle).unwrap();
            assert!(Some(kept) == seal(&bundle));
            assert!(cache.walks.lock().unwrap()[&bundle].sealed.holds());
            seals.push(kept);
        }
        // Only the read left the seal as it was.
        assert!(seals[0] == seals[1]);
        for (index, seal) in seals.iter().enumerate().skip(2) {
            assert!(!seals[..index].contains(seal));
        }

        std::fs::remove_dir_all(&bundle).unwrap();
        assert!(cache.seal(&bundle).is_none());
        assert!(cache.walks.lock().unwrap().is_empty());
    }

    /// A cache that keeps the walk of a bundle made a moment ago, as the real
    /// one keeps the walk of a bundle left alone for a few seconds. A test
    /// cannot set a change time back.
    fn settled_cache() -> BundleCache {
        BundleCache::unsettled_for(-3600)
    }

    #[test]
    fn a_bundle_changed_a_moment_ago_is_walked_again_and_its_walk_not_kept() {
        let (_temp, bundle) = fixture_bundle();
        let cache = BundleCache::default();
        let first = cache.seal(&bundle).unwrap();
        assert!(cache.walks.lock().unwrap().is_empty());
        // An entry added within the second its folder last changed in: on a
        // volume keeping whole seconds the folder's times stay as they were.
        std::fs::write(bundle.join("Contents/Resources/app/added.js"), b"").unwrap();
        assert!(cache.seal(&bundle).unwrap() != first);
        assert!(cache.walks.lock().unwrap().is_empty());
        // The same bundle's walk is kept once it counts as settled.
        let settled = settled_cache();
        settled.seal(&bundle).unwrap();
        assert!(settled.walks.lock().unwrap().contains_key(&bundle));
    }

    #[test]
    fn a_new_bundle_takes_the_place_of_the_walk_used_longest_ago_alone() {
        let cache = settled_cache();
        let kept = |bundle: &Path| cache.walks.lock().unwrap().contains_key(bundle);
        let bundles: Vec<_> = (0..KEPT_WALKS + 2).map(|_| fixture_bundle()).collect();
        let paths: Vec<_> = bundles.iter().map(|(_, bundle)| bundle.as_path()).collect();
        for bundle in &paths[..KEPT_WALKS] {
            cache.seal(bundle).unwrap();
        }
        // The first is used again, so the second is now the one used longest
        // ago, and then the third.
        cache.seal(paths[0]).unwrap();
        for (index, bundle) in paths[KEPT_WALKS..].iter().enumerate() {
            cache.seal(bundle).unwrap();
            assert!(kept(bundle) && kept(paths[0]));
            assert!(!kept(paths[index + 1]));
            assert_eq!(cache.walks.lock().unwrap().len(), KEPT_WALKS);
        }
        assert!(kept(paths[KEPT_WALKS - 1]));
        // One dropped to make room is walked and kept again.
        assert!(cache.seal(paths[1]) == seal(paths[1]));
        assert!(kept(paths[1]));
    }

    /// The times a program can set are not all a seal goes by (#2627).
    #[test]
    fn a_rewrite_with_its_modified_time_put_back_still_changes_the_seal() {
        let (_temp, bundle) = fixture_bundle();
        let cache = settled_cache();
        let resource = bundle.join("Contents/Resources/app/main.js");
        let before = std::fs::metadata(&resource).unwrap();
        let sealed = cache.seal(&bundle).unwrap();
        // Let the change time move even on a volume keeping coarse times.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&resource, b"evil").unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(&resource)
            .unwrap();
        file.set_modified(before.modified().unwrap()).unwrap();
        drop(file);
        let after = std::fs::metadata(&resource).unwrap();
        assert_eq!(
            (after.ino(), after.size(), after.mtime(), after.mtime_nsec()),
            (
                before.ino(),
                before.size(),
                before.mtime(),
                before.mtime_nsec()
            )
        );
        assert!(seal(&bundle).unwrap() != sealed);
        assert!(cache.seal(&bundle).unwrap() != sealed);
    }

    #[test]
    fn a_missing_or_unreadable_bundle_has_no_seal() {
        let (temp, bundle) = fixture_bundle();
        assert!(seal(&temp.path().join("Absent.app")).is_none());
        assert!(seal(&bundle.join("Contents/MacOS/Antigravity")).is_none());
        let closed = bundle.join("Contents/Resources/app");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = seal(&bundle).is_none();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unreadable);
    }

    #[test]
    fn a_bundle_is_verified_once_until_one_of_its_files_changes() {
        let (_temp, bundle) = fixture_bundle();
        let cache = BundleCache::default();
        let calls = std::cell::Cell::new(0);
        let verify = |_: &Path| {
            calls.set(calls.get() + 1);
            true
        };
        for _ in 0..5 {
            assert!(cache.trusted(&bundle, verify));
        }
        assert_eq!(calls.get(), 1);

        std::fs::write(bundle.join("Contents/Resources/app/main.js"), b"evil").unwrap();
        assert!(cache.trusted(&bundle, verify));
        assert!(cache.trusted(&bundle, verify));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn a_bundle_changed_while_it_was_verified_is_not_trusted() {
        let (_temp, bundle) = fixture_bundle();
        let cache = BundleCache::default();
        let resource = bundle.join("Contents/Resources/app/main.js");
        assert!(!cache.trusted(&bundle, |_| {
            std::fs::write(&resource, b"evil").unwrap();
            true
        }));
    }

    #[test]
    fn a_bundle_that_cannot_be_sealed_is_verified_every_time() {
        let (temp, _bundle) = fixture_bundle();
        let cache = BundleCache::default();
        let calls = std::cell::Cell::new(0);
        let absent = temp.path().join("Absent.app");
        for _ in 0..3 {
            assert!(cache.trusted(&absent, |_| {
                calls.set(calls.get() + 1);
                true
            }));
        }
        assert_eq!(calls.get(), 3);
    }

    /// Prints what one verification and one seal of the installed app cost.
    #[test]
    #[ignore = "needs Antigravity installed; prints timings"]
    fn the_installed_antigravity_seal_costs_far_less_than_its_verification() {
        let bundle = Path::new("/Applications/Antigravity.app");
        let time = |work: &dyn Fn() -> bool| {
            let at = std::time::Instant::now();
            assert!(work());
            at.elapsed()
        };
        let verified = time(&|| trusted_antigravity_bundle(bundle));
        let sealed = time(&|| seal(bundle).is_some());
        let cache = SignatureCache::default();
        assert!(cache.trusted_antigravity_bundle(bundle));
        let kept = time(&|| cache.trusted_antigravity_bundle(bundle));
        eprintln!("verify {verified:?}, seal {sealed:?}, kept verdict {kept:?}");
        assert!(kept < verified / 5);
        // A kept verdict rechecks the last walk, and opens no folder.
        assert!(kept < sealed);
    }

    #[test]
    fn a_file_outside_the_app_folders_is_never_installed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Cursor Helper (Plugin)");
        std::fs::write(&file, b"").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!installed_app_file(&file));
        assert!(!installed_app_file(Path::new(
            "/Applications-copy/Cursor.app/Contents/MacOS/Cursor"
        )));
    }
}
