//! A custom Relay host. Running it starts a real daemon. The offline test
//! uses an isolated Core and temporary paths instead.
use agent_relay_node::relay::{daemon, harness::extension};
fn main() {
    extension::install(&[foo_adapter::FOO]).expect("Foo registration");
    daemon::serve(daemon::ServeOptions {
        socket: None,
        app_data_dir: None,
        exit_on_stdin_eof: false,
        headless: false,
        connect_ephemeral: false,
        cli_managed: true,
    })
    .expect("serve Relay");
}
