//! A build's version and Git revision, for a build script. `build.rs` here
//! stamps them into `agent_relay_build_info`; `agent-relay-node`'s build
//! script reads them for its own executables' Windows file properties.

use super::build_version;
use std::{env, fs, path::PathBuf, process::Command};

pub struct Identity {
    pub version: String,
    // `agent-relay-node`'s build script reads the version alone.
    #[allow(dead_code)]
    pub revision: String,
}

/// Git in the builder's repository: AGENT_RELAY_PROBE_GIT_DIR when a crate
/// building this one as a dependency names its own checkout, else this
/// crate's.
fn git(args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    if let Some(dir) = env::var_os("AGENT_RELAY_PROBE_GIT_DIR").filter(|dir| !dir.is_empty()) {
        command.arg("-C").arg(dir);
    }
    let output = command.args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// A Git file's absolute path, which Cargo needs for its watch: relative
/// answers are relative to the directory git ran in, not this crate. Git
/// before 2.31 has no `--path-format`, so its answer is made absolute here.
fn git_path(name: &str) -> Option<PathBuf> {
    if let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", name]) {
        return Some(PathBuf::from(path));
    }
    let path = PathBuf::from(git(&["rev-parse", "--git-path", name])?);
    if path.is_absolute() {
        return Some(path);
    }
    let base = env::var_os("AGENT_RELAY_PROBE_GIT_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::current_dir().ok())?;
    Some(base.join(path))
}

/// Reads the identity and tells Cargo what changes it: the version
/// variables, the builder's changelog, and Git's HEAD and its ref.
pub fn identity() -> Identity {
    println!("cargo:rerun-if-env-changed=AGENT_RELAY_PROBE_VERSION");
    println!("cargo:rerun-if-env-changed=AGENT_RELAY_PROBE_BASE_VERSION");
    println!("cargo:rerun-if-env-changed=AGENT_RELAY_PROBE_CHANGELOG");
    println!("cargo:rerun-if-env-changed=AGENT_RELAY_PROBE_GIT_DIR");
    // The revision depends on HEAD and its ref, not the staging index.
    // Resolve through git so linked worktrees also track their own HEAD.
    if let Some(path) = git_path("HEAD") {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(path) = git_path(&reference) {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let revision = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".into());
    // A release passes its full version in AGENT_RELAY_PROBE_VERSION (relay
    // releases pass the relay version). A development build is
    // `<base>-dev+<revision>`: the base is AGENT_RELAY_PROBE_BASE_VERSION, or
    // the newest release in AGENT_RELAY_PROBE_CHANGELOG, when the builder
    // orders its own builds, else the crate version. The Git revision is
    // build metadata only: hashes have no chronological ordering.
    // AGENT_RELAY_PROBE_CHANGELOG names, by absolute path, a changelog whose
    // newest non-empty `## v` heading is that base, read on every build that
    // changes it, so a builder whose own builds are ordered by its releases
    // need not keep a version in step by hand. A configured changelog that
    // cannot be read, or names no release, fails the build rather than
    // stamping a version that orders below them all.
    // Read only when no override supplies the version: an override must
    // build whatever the changelog holds.
    let overridden = [
        "AGENT_RELAY_PROBE_VERSION",
        "AGENT_RELAY_PROBE_BASE_VERSION",
    ]
    .iter()
    .any(|key| env::var(key).is_ok_and(|value| !value.trim().is_empty()));
    let changelog_base = env::var_os("AGENT_RELAY_PROBE_CHANGELOG")
        .filter(|path| !path.is_empty() && !overridden)
        .map(PathBuf::from)
        .map(|path| {
            println!("cargo:rerun-if-changed={}", path.display());
            let text = fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!("AGENT_RELAY_PROBE_CHANGELOG {}: {error}", path.display())
            });
            text.lines()
                .filter_map(|line| line.strip_prefix("## v"))
                .map(str::trim)
                .find(|heading| !heading.is_empty())
                .unwrap_or_else(|| {
                    panic!(
                        "AGENT_RELAY_PROBE_CHANGELOG {} has no `## v<version>` release heading",
                        path.display()
                    )
                })
                .to_owned()
        });
    let base = env::var("AGENT_RELAY_PROBE_BASE_VERSION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or(changelog_base)
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap());
    let version = env::var("AGENT_RELAY_PROBE_VERSION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| build_version::development_version(&base, &revision));
    Identity { version, revision }
}
