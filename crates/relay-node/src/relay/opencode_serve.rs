//! Starting `opencode serve` for this core: one server on a loopback port of
//! its own, with Basic credentials and a marker that only its environment
//! holds. Probe-managed OpenCode sessions (`managed_sessions`) and spawned
//! OpenCode agents (`harness::opencode`) both start their server here, then
//! bind a session to it (`opencode_existing::Binding`), which delivery proves
//! again before every request: the exact process, its listener, its
//! credentials and the session's identity.
//!
//! OpenCode has no socket-activation interface, so the port reserved here is
//! released before the server binds it. A server that loses that narrow race
//! exits; that kernel fact is detected and the start retried on a fresh port.

use crate::relay::opencode_existing::{credential_reference, Binding};
use crate::relay::process::{ProcessInfo, ProcessTable, ProcessWatch};
use crate::relay::store::random_hex;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The environment variable that carries a server's marker, which its
/// binding's credential reference is sealed with.
pub const MARKER: &str = "AGENT_RELAY_MANAGED_SESSION_MARKER";

/// How many fresh ports a start tries.
const ATTEMPTS: usize = 3;

/// One `opencode serve` this core started and found running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Served {
    /// The exact process, read twice from the kernel.
    pub process: ProcessInfo,
    /// `http://127.0.0.1:<port>`.
    pub endpoint: String,
    pub marker: String,
    /// The OpenCode binary the process runs, as the kernel reports it, once
    /// it runs one (its file is named `opencode`). A launcher such as a
    /// mise or asdf shim, or a wrapper script, execs the real binary from
    /// another path, so the path that was started is not the one the
    /// process runs; the binding pins this one instead (`binding`).
    pub executable: Option<PathBuf>,
}

impl Served {
    /// The binding of `session_id`, in `directory`, on this server for the
    /// authority (`workspace_id`, `owner_id`), its credential reference
    /// sealed with the marker. OpenCode's project and workspace ids are
    /// still to be read back (`opencode_existing::inspect_session`).
    ///
    /// It pins the OpenCode binary the process runs (`executable`), or the
    /// `launched` path while the process has not exec'd one yet. Delivery
    /// proves the process runs exactly the pinned binary, so pinning a
    /// shim the process left behind would refuse every request.
    pub fn binding(
        &self,
        (workspace_id, owner_id): (&str, &str),
        session_id: &str,
        launched: &Path,
        directory: &Path,
    ) -> Binding {
        let executable = self.executable.as_deref().unwrap_or(launched);
        let mut binding = Binding {
            relay_workspace_id: workspace_id.to_string(),
            owner_id: owner_id.to_string(),
            session_id: session_id.to_string(),
            endpoint: self.endpoint.clone(),
            server_pid: self.process.pid,
            server_start: self.process.start,
            server_uid: self.process.uid,
            executable: executable.to_path_buf(),
            directory: directory.to_path_buf(),
            project_id: "pending-readback".into(),
            model_options: Default::default(),
            opencode_workspace_id: None,
            api: Default::default(),
            credential_reference: String::new(),
        };
        binding.credential_reference = credential_reference(&binding, &self.marker);
        binding
    }
}

/// Starts `opencode` with these arguments and this environment, in the
/// background; its pid.
pub type Start<'a> = dyn Fn(&[OsString], &BTreeMap<String, String>) -> Result<i32, ()> + 'a;

/// A server that did not start, or never became ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotServed;

impl std::fmt::Display for NotServed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OpenCode server did not start or become ready")
    }
}

impl std::error::Error for NotServed {}

/// How to start one server.
pub struct Serve<'a> {
    pub table: &'a dyn ProcessTable,
    /// The uid the server must run as.
    pub owner_uid: u32,
    /// Its environment, before the marker and credentials are added.
    pub environment: BTreeMap<String, String>,
    /// How long it gets, over every attempt, to come up and be ready.
    pub timeout: Duration,
    pub start: &'a Start<'a>,
    /// Ends a server that never became ready.
    pub terminate: &'a dyn Fn(ProcessInfo),
}

/// `serve --hostname 127.0.0.1 --port <port>`.
pub fn arguments(port: u16) -> [OsString; 5] {
    [
        "serve".into(),
        "--hostname".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string().into(),
    ]
}

/// Starts a server and returns what `ready` makes of it, once `ready`
/// answers: it is asked, every tenth of a second, while the server's exact
/// process runs as `owner_uid`. A server that never becomes ready is ended.
/// Nothing is started on Windows, where the routes that bind its sessions
/// (managed sessions and spawned OpenCode) are not available.
pub fn serve<T>(
    serve: &Serve<'_>,
    ready: &mut dyn FnMut(&Served) -> Option<T>,
) -> Result<T, NotServed> {
    if !crate::relay::existing_session::platform::SUPPORTED {
        return Err(NotServed);
    }
    let deadline = Instant::now() + serve.timeout;
    for _ in 0..ATTEMPTS {
        let marker = random_hex(64);
        let mut environment = serve.environment.clone();
        environment.insert(MARKER.into(), marker.clone());
        environment.insert(
            "OPENCODE_SERVER_USERNAME".into(),
            format!("relay-{}", random_hex(16)),
        );
        environment.insert("OPENCODE_SERVER_PASSWORD".into(), random_hex(64));
        let port = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.local_addr())
            .map_err(|_| NotServed)?
            .port();
        let endpoint = format!("http://127.0.0.1:{port}");
        let pid = (serve.start)(&arguments(port), &environment).map_err(|()| NotServed)?;
        let watch = ProcessWatch::new(pid, serve.owner_uid);
        let found = watch.wait_until(
            serve.table,
            deadline,
            |table, pid| {
                // A detached PID might already have been reused before the
                // first kernel read. Prove the launch before recording it.
                (table.environment_var(pid, MARKER).as_deref() == Some(&marker))
                    .then(|| crate::relay::opencode::opencode_executable(table, pid))
            },
            |process, executable| {
                ready(&Served {
                    process,
                    endpoint: endpoint.clone(),
                    marker: marker.clone(),
                    executable,
                })
            },
            serve.terminate,
        );
        if let Some(result) = found {
            return Ok(result);
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    Err(NotServed)
}

// `serve` starts nothing on Windows.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};
    use std::cell::RefCell;

    fn table() -> FakeProcesses {
        FakeProcesses::default()
    }

    #[test]
    fn a_server_starts_with_its_own_port_marker_and_credentials() {
        let table = table();
        let started = RefCell::new(Vec::new());
        let start = |arguments: &[OsString], environment: &BTreeMap<String, String>| {
            started
                .borrow_mut()
                .push((arguments.to_vec(), environment.clone()));
            table.insert(
                4242,
                FakeProcess {
                    environment: environment.clone().into_iter().collect(),
                    uid: 501,
                    start: 7,
                    ..FakeProcess::default()
                },
            );
            Ok(4242)
        };
        let terminate = |_: ProcessInfo| panic!("a ready server is kept");
        let serve_it = Serve {
            table: &table,
            owner_uid: 501,
            environment: BTreeMap::from([("PATH".to_string(), "/bin".to_string())]),
            timeout: Duration::from_secs(5),
            start: &start,
            terminate: &terminate,
        };
        let mut asked = 0;
        let served = serve(&serve_it, &mut |served: &Served| {
            asked += 1;
            (asked == 3).then(|| served.clone())
        })
        .unwrap();
        assert_eq!(asked, 3);
        let started = started.into_inner();
        assert_eq!(started.len(), 1);
        let (arguments, environment) = &started[0];
        let port = arguments[4].to_string_lossy().into_owned();
        assert_eq!(
            arguments[..4],
            ["serve", "--hostname", "127.0.0.1", "--port"]
        );
        assert_eq!(served.endpoint, format!("http://127.0.0.1:{port}"));
        assert_eq!(served.process.pid, 4242);
        assert_eq!(environment["PATH"], "/bin");
        assert_eq!(environment[MARKER], served.marker);
        assert_eq!(served.marker.len(), 64);
        assert!(environment["OPENCODE_SERVER_USERNAME"].starts_with("relay-"));
        assert_eq!(environment["OPENCODE_SERVER_PASSWORD"].len(), 64);
        let binding = served.binding(("w", "o"), "ses_abcd", Path::new("/x"), Path::new("/d"));
        assert_eq!(
            binding.credential_reference,
            credential_reference(&binding, &served.marker)
        );
        assert_eq!((binding.server_pid, binding.server_start), (4242, 7));
    }

    #[test]
    fn a_reused_pid_is_never_probed_or_ended_and_a_fresh_launch_can_succeed() {
        let table = table();
        let launches = RefCell::new(Vec::new());
        let start = |_: &[OsString], environment: &BTreeMap<String, String>| {
            let mut launches = launches.borrow_mut();
            launches.push(environment.clone());
            // Even the fresh launch can be given the same numeric PID.
            table.insert(
                42,
                FakeProcess {
                    uid: 501,
                    start: launches.len() as u64,
                    environment: environment.clone().into_iter().collect(),
                    ..Default::default()
                },
            );
            Ok(42)
        };
        let config = Serve {
            table: &table,
            owner_uid: 501,
            environment: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            start: &start,
            terminate: &|_| panic!("neither the replacement nor the ready server is ours to stop"),
        };
        let mut probed = Vec::new();
        let result = serve(&config, &mut |served| {
            probed.push(served.process.start);
            if served.process.start == 1 {
                let mut replacement = table.process_record(42).unwrap();
                replacement.start = 99;
                table.insert(42, replacement);
                return None;
            }
            Some(served.process.start)
        });
        assert_eq!(result, Ok(2));
        assert_eq!(probed, [1, 2]);
        let launches = launches.into_inner();
        assert_eq!(launches.len(), 2);
        for key in [
            MARKER,
            "OPENCODE_SERVER_USERNAME",
            "OPENCODE_SERVER_PASSWORD",
        ] {
            assert_ne!(launches[0][key], launches[1][key]);
        }
    }

    #[test]
    fn confirmed_exit_uses_only_the_bounded_launch_attempts() {
        let table = table();
        table.gone.lock().unwrap().insert(42);
        let attempts = std::cell::Cell::new(0);
        let config = Serve {
            table: &table,
            owner_uid: 501,
            environment: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            start: &|_, _| {
                attempts.set(attempts.get() + 1);
                Ok(42)
            },
            terminate: &|_| panic!("already exited"),
        };
        assert_eq!(serve(&config, &mut |_| Some(())), Err(NotServed));
        assert_eq!(attempts.get(), ATTEMPTS);
    }

    #[test]
    fn a_pid_reused_before_the_first_read_is_not_a_cleanup_target() {
        let table = table();
        table.insert(
            42,
            FakeProcess {
                uid: 501,
                start: 9,
                ..Default::default()
            },
        );
        let config = Serve {
            table: &table,
            owner_uid: 501,
            environment: BTreeMap::new(),
            timeout: Duration::from_millis(150),
            start: &|_, _| Ok(42),
            terminate: &|_| panic!("never proved the launch marker"),
        };
        assert_eq!(serve(&config, &mut |_| Some(())), Err(NotServed));
    }

    #[test]
    fn a_server_that_never_becomes_ready_is_ended() {
        let table = table();
        let ended = RefCell::new(Vec::new());
        let start = |_: &[OsString], environment: &BTreeMap<String, String>| {
            table.insert(
                99,
                FakeProcess {
                    environment: environment.clone().into_iter().collect(),
                    uid: 501,
                    start: 3,
                    ..FakeProcess::default()
                },
            );
            Ok(99)
        };
        let terminate = |process: ProcessInfo| ended.borrow_mut().push(process.pid);
        let serve_it = Serve {
            table: &table,
            owner_uid: 501,
            environment: BTreeMap::new(),
            timeout: Duration::from_millis(300),
            start: &start,
            terminate: &terminate,
        };
        assert_eq!(
            serve(&serve_it, &mut |_: &Served| None::<()>),
            Err(NotServed)
        );
        assert_eq!(ended.into_inner(), [99]);
    }

    #[test]
    fn a_server_of_another_user_is_never_ready() {
        let table = table();
        let start = |_: &[OsString], environment: &BTreeMap<String, String>| {
            table.insert(
                99,
                FakeProcess {
                    environment: environment.clone().into_iter().collect(),
                    uid: 0,
                    start: 3,
                    ..FakeProcess::default()
                },
            );
            Ok(99)
        };
        let terminate = |_: ProcessInfo| panic!("never seen as ours");
        let serve_it = Serve {
            table: &table,
            owner_uid: 501,
            environment: BTreeMap::new(),
            timeout: Duration::from_millis(250),
            start: &start,
            terminate: &terminate,
        };
        assert_eq!(serve(&serve_it, &mut |_: &Served| Some(())), Err(NotServed));
    }

    /// A launcher shim (mise's `opencode` script on Linux) execs the real
    /// binary from another path: the binding pins the binary the process
    /// runs, which delivery proves, not the shim that was started.
    #[test]
    fn a_server_started_through_a_shim_pins_the_binary_it_runs() {
        let table = table();
        let real = PathBuf::from("/home/u/.local/share/mise/installs/opencode/1.18.31/opencode");
        let start = |_: &[OsString], environment: &BTreeMap<String, String>| {
            table.insert(
                77,
                FakeProcess {
                    environment: environment.clone().into_iter().collect(),
                    uid: 501,
                    start: 3,
                    executable: Some(real.clone()),
                    ..FakeProcess::default()
                },
            );
            Ok(77)
        };
        let terminate = |_: ProcessInfo| panic!("a ready server is kept");
        let serve_it = Serve {
            table: &table,
            owner_uid: 501,
            environment: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            start: &start,
            terminate: &terminate,
        };
        let served = serve(&serve_it, &mut |served: &Served| Some(served.clone())).unwrap();
        assert_eq!(served.executable.as_deref(), Some(real.as_path()));
        let shim = Path::new("/home/u/.local/bin/opencode");
        let binding = served.binding(("w", "o"), "ses_abcd", shim, Path::new("/d"));
        assert_eq!(binding.executable, real);
        assert_eq!(
            binding.credential_reference,
            credential_reference(&binding, &served.marker)
        );
    }

    /// While the shim still runs (bash, then mise), nothing named
    /// `opencode` runs yet, so the started path stays pinned and the proof
    /// waits for the exec.
    #[test]
    fn a_server_still_in_its_shim_pins_the_started_path() {
        let table = table();
        let start = |_: &[OsString], environment: &BTreeMap<String, String>| {
            table.insert(
                78,
                FakeProcess {
                    environment: environment.clone().into_iter().collect(),
                    uid: 501,
                    start: 3,
                    executable: Some(PathBuf::from("/usr/bin/bash")),
                    ..FakeProcess::default()
                },
            );
            Ok(78)
        };
        let terminate = |_: ProcessInfo| panic!("a ready server is kept");
        let serve_it = Serve {
            table: &table,
            owner_uid: 501,
            environment: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            start: &start,
            terminate: &terminate,
        };
        let served = serve(&serve_it, &mut |served: &Served| Some(served.clone())).unwrap();
        assert_eq!(served.executable, None);
        let shim = Path::new("/home/u/.local/bin/opencode");
        let binding = served.binding(("w", "o"), "ses_abcd", shim, Path::new("/d"));
        assert_eq!(binding.executable, shim);
    }
}
