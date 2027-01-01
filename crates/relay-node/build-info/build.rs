//! Stamps `RELAY_DESKTOP_VERSION` and `RELAY_DESKTOP_REVISION` (`stamp.rs`).

mod build_version;
mod stamp;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=stamp.rs");
    println!("cargo:rerun-if-changed=build_version.rs");
    let identity = stamp::identity();
    println!("cargo:rustc-env=RELAY_DESKTOP_VERSION={}", identity.version);
    println!(
        "cargo:rustc-env=RELAY_DESKTOP_REVISION={}",
        identity.revision
    );
}
