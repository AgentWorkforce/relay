//! `agent-relay-node`: the core's command line (`cli::main`).

use agent_relay_node::build_info::{stamp, BuildInfo};

fn main() {
    // Before anything reads the version: the library is compiled without
    // one (`agent_relay_node::build_info`).
    let build = BuildInfo {
        version: agent_relay_build_info::VERSION,
        revision: agent_relay_build_info::BUILD_REVISION,
    };
    if let Err(refused) = stamp(build) {
        eprintln!("agent-relay-node {}: {refused}", build.version);
        std::process::exit(1);
    }
    agent_relay_node::cli::main();
}
