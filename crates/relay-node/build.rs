mod build_site;
// The library is not stamped with the build's version or Git revision, so
// its output is reused from one version to the next: executables stamp it
// at start-up (`src/build_info.rs`). This script reads the version only for
// this package's own Windows executables (`windows_resources`).
#[path = "build-info/build_version.rs"]
mod build_version;
#[path = "build-info/stamp.rs"]
mod stamp;

use std::{env, fs, path::PathBuf, process::Command};

/// 8 MB of stack for a Windows program's main thread, as on macOS and Linux;
/// the default there is 1 MB. Without optimization the function clap derives to
/// list every `RelayCommands` subcommand keeps each one on its stack: a frame of
/// over 1 MB in one generated function, so there is no value here to box. Only
/// the main thread reads the command line.
fn main_stack() {
    const BYTES: usize = 8 * 1024 * 1024;
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:{BYTES}");
    } else {
        println!("cargo:rustc-link-arg-bins=-Wl,--stack,{BYTES}");
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=AGENT_RELAY_SITE_URL");
    println!("cargo:rerun-if-env-changed=AGENT_RELAY_URL_SCHEME");
    println!("cargo:rerun-if-changed=build_site.rs");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-changed=build-info/stamp.rs");
    println!("cargo:rerun-if-changed=build-info/build_version.rs");
    main_stack();
    built_in_site();
    windows_resources();
}

/// The Cloud site and link scheme this build is made for, fixed here and
/// nowhere at run time: `AGENT_RELAY_SITE_URL` (`links::built_in_site_url`,
/// `https://agentrelay.com` when unset) and `AGENT_RELAY_URL_SCHEME`
/// (`links::built_in_url_scheme`, `agentrelay` when unset). Each is checked
/// (`build_site.rs`) so a build for a wrong site or scheme fails here, with
/// the reason, and the checked, normalized value is what `option_env!` reads.
fn built_in_site() {
    let read = |key: &str| {
        env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    if let Some(value) = read("AGENT_RELAY_SITE_URL") {
        let origin = build_site::site_origin(&value).unwrap_or_else(|reason| {
            panic!(
                "AGENT_RELAY_SITE_URL `{value}` is not a site this build can talk to: {reason}. \
                 Set it to https://<host>, or to http://localhost[:port] or \
                 http://127.0.0.1[:port] for a site served on this computer, with no \
                 user info, path, query or fragment; or leave it unset for https://agentrelay.com."
            )
        });
        println!("cargo:rustc-env=AGENT_RELAY_SITE_URL={origin}");
    }
    if let Some(value) = read("AGENT_RELAY_URL_SCHEME") {
        let scheme = build_site::url_scheme(&value).unwrap_or_else(|reason| {
            panic!(
                "AGENT_RELAY_URL_SCHEME `{value}` is not a scheme for the app's links: {reason}. \
                 Leave it unset for agentrelay."
            )
        });
        println!("cargo:rustc-env=AGENT_RELAY_URL_SCHEME={scheme}");
    }
}

/// On Windows, embeds the Agent Relay icon and the release version in the
/// executables when `AGENT_RELAY_WINDOWS_ICON` names an `.ico`, as
/// `scripts/build-windows.sh` does: Explorer, the Start menu shortcut and the
/// taskbar show the icon, and Properties › Details the version. Without it the
/// executables build as before, with no resources.
fn windows_resources() {
    println!("cargo:rerun-if-env-changed=AGENT_RELAY_WINDOWS_ICON");
    println!("cargo:rerun-if-env-changed=WINDRES");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Some(icon) = env::var_os("AGENT_RELAY_WINDOWS_ICON").filter(|icon| !icon.is_empty()) else {
        return;
    };
    let icon = PathBuf::from(icon);
    assert!(
        icon.is_file(),
        "AGENT_RELAY_WINDOWS_ICON is not a file: {}",
        icon.display()
    );
    println!("cargo:rerun-if-changed={}", icon.display());
    // Only this package's own executables take the resources, and they are
    // built with `production-binaries`. A crate that embeds the library and
    // sets the icon for its own executables must not make this script, and
    // so the library, depend on the version.
    if env::var_os("CARGO_FEATURE_PRODUCTION_BINARIES").is_none() {
        return;
    }
    let version = stamp::identity().version;
    let version = version.as_str();

    // FILEVERSION takes four 16-bit numbers: 2026.10.9-rc.1 is 2026,10,9,0.
    let mut numbers: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|part| part.parse().unwrap_or(0))
        .collect();
    numbers.resize(4, 0);
    let numeric = numbers
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let quoted = |text: &str| text.replace('\\', "/").replace('"', "\"\"");
    let script = format!(
        "1 ICON \"{icon}\"\n\
         1 VERSIONINFO\n\
         FILEVERSION {numeric}\n\
         PRODUCTVERSION {numeric}\n\
         BEGIN\n\
         \x20 BLOCK \"StringFileInfo\"\n\
         \x20 BEGIN\n\
         \x20   BLOCK \"040904B0\"\n\
         \x20   BEGIN\n\
         \x20     VALUE \"FileDescription\", \"Agent Relay\"\n\
         \x20     VALUE \"ProductName\", \"Agent Relay\"\n\
         \x20     VALUE \"FileVersion\", \"{version}\"\n\
         \x20     VALUE \"ProductVersion\", \"{version}\"\n\
         \x20   END\n\
         \x20 END\n\
         \x20 BLOCK \"VarFileInfo\"\n\
         \x20 BEGIN\n\
         \x20   VALUE \"Translation\", 0x409, 1200\n\
         \x20 END\n\
         END\n",
        icon = quoted(&icon.display().to_string()),
        version = quoted(version),
    );
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc = out.join("agent-relay.rc");
    let object = out.join("agent-relay-resources.o");
    fs::write(&rc, script).unwrap();
    // MSYS2's clang toolchain ships windres (llvm-windres); the script needs
    // no C preprocessor.
    let windres = env::var("WINDRES").unwrap_or_else(|_| "windres".into());
    let status = Command::new(&windres)
        .args(["--no-preprocess", "-O", "coff", "-i"])
        .arg(&rc)
        .arg("-o")
        .arg(&object)
        .status()
        .unwrap_or_else(|error| panic!("could not run {windres}: {error}"));
    assert!(
        status.success(),
        "{windres} could not compile {}",
        rc.display()
    );
    println!("cargo:rustc-link-arg-bins={}", object.display());
}
