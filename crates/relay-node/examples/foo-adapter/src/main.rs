//! A custom Relay host. Running it starts a real daemon. The offline test
//! uses an isolated Core and temporary paths instead.
use agent_relay_node::relay::{daemon, harness::extension};
fn options(root: std::path::PathBuf) -> daemon::ServeOptions {
    assert!(
        root.is_absolute(),
        "FOO_RELAY_ROOT must be an absolute directory"
    );
    let host = root.join("foo-relay");
    daemon::ServeOptions {
        socket: Some(host.join("run/foo.sock")),
        app_data_dir: Some(host.join("data")),
        exit_on_stdin_eof: false,
        headless: false,
        connect_ephemeral: false,
        cli_managed: true,
        observer: false,
    }
}

fn main() {
    let root = std::env::var_os("FOO_RELAY_ROOT")
        .expect("set FOO_RELAY_ROOT to a private absolute directory for this example");
    extension::install(&[foo_adapter::FOO]).expect("Foo registration");
    daemon::serve(options(root.into())).expect("serve Relay");
}

#[test]
fn host_overrides_both_stock_paths() {
    let root = tempfile::tempdir().unwrap();
    let host = options(root.path().to_owned());
    assert_eq!(
        host.socket.unwrap(),
        root.path().join("foo-relay/run/foo.sock")
    );
    assert_eq!(
        host.app_data_dir.unwrap(),
        root.path().join("foo-relay/data")
    );
}
