//! The standalone receive-only core for a hosted muse.ai inbox.
mod cloud;
mod spool;

use self::cloud::{Binding, Cloud, Config, Identity};
use self::spool::{lock_file, Message, Spool};
use crate::platform::fs::{create_private_dir, write_atomic};
use crate::relay::backoff::{RelaycastBackoff, WorkspaceScope};
use crate::relay::cloud_login::DeviceLogin;
use crate::relay::cloud_session::CloudError;
use crate::relay::daemon::SafeError;
use crate::relay::push::{PushChannel, PushContext, PushSignal, PushState, PushTarget, PushTiming};
use crate::relay::store::random_uuid;
use crate::relay::workspace::{validated_base_url, Secret};
use anyhow::Result;
use clap::{Args, Subcommand};
use serde_json::json;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const PAGE_SIZE: usize = 100;

#[derive(Args)]
pub(super) struct Command {
    /// Owner-private state directory. Defaults to ~/.local/state/agent-relay/muse-hooks.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Approve this device for the Muse OAuth inbox shown by relay_events_status.
    SignIn {
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        grant: String,
        #[arg(long)]
        agent_id: String,
        /// Take over a previous receiver for this inbox after stopping its hook.
        #[arg(long)]
        replace_receiver: bool,
    },
    /// Run the receive-only core in the foreground.
    Serve,
    /// Release the queue back to Cloud after stopping the receiver.
    Disconnect,
    /// Start the core if needed and print wake or silent for Muse hooks.add.
    Tick,
    /// Show receiver and local spool status.
    Status,
    /// Claim one message and print its JSON. Prints nothing on an empty inbox.
    Take,
    /// Mark an already claimed message handled.
    Finish {
        #[arg(long)]
        id: String,
    },
}

pub(super) fn run(command: Command) -> Result<()> {
    let root = command
        .state_dir
        .or_else(|| {
            crate::platform::home_dir().map(|home| home.join(".local/state/agent-relay/muse-hooks"))
        })
        .ok_or_else(|| SafeError("Muse hooks needs a home or --state-dir.".into()))?;
    let root = std::path::absolute(root)?;
    create_private_dir(&root)?;
    let config = root.join("device.json");
    let inbox = root.join("inbox");
    let spool = Spool::open(&inbox)?;

    match command.action {
        Action::SignIn {
            workspace,
            grant,
            agent_id,
            replace_receiver,
        } => {
            let _lease = stopped_lease(&root)?;
            persist_spool_directories(&inbox)?;
            let identity = Identity {
                workspace_id: workspace,
                grant_id: grant,
                agent_id,
            };
            tokio::runtime::Runtime::new()?.block_on(sign_in(config, identity, replace_receiver))
        }
        Action::Serve => {
            let _lease = stopped_lease(&root)?;
            persist_spool_directories(&inbox)?;
            tokio::runtime::Runtime::new()?.block_on(serve(&root, config, &spool))
        }
        Action::Disconnect => {
            let _lease = stopped_lease(&root)?;
            let saved = Config::read(&config)?;
            let cloud = Cloud::new(config, saved);
            tokio::runtime::Runtime::new()?
                .block_on(cloud.call("disconnect", &[]))
                .map_err(safe_cloud)?;
            write_atomic(&root.join("setup-required"), b"")?;
            Ok(())
        }
        Action::Tick => {
            if config.is_file() && !root.join("setup-required").is_file() && !running(&root)? {
                if let Err(error) = start(&root) {
                    eprintln!("{error}");
                }
            }
            println!(
                "{}",
                if spool.has_pending()? {
                    "wake"
                } else {
                    "silent"
                }
            );
            Ok(())
        }
        Action::Status => {
            let active = running(&root)?;
            let transport = if root.join("setup-required").is_file() {
                Some("setup-required".into())
            } else if active {
                fs::read_to_string(root.join("status")).ok()
            } else {
                None
            };
            let pid = active
                .then(|| fs::read_to_string(root.join("pid")).ok())
                .flatten()
                .and_then(|value| value.parse::<u32>().ok());
            println!(
                "{}",
                json!({ "configured": config.is_file(), "running": active,
                "pending": spool.has_pending()?, "transport": transport, "pid": pid })
            );
            Ok(())
        }
        Action::Take => {
            if let Some(message) = spool.take()? {
                println!("{}", serde_json::to_string(&message)?);
            }
            Ok(())
        }
        Action::Finish { id } => Ok(spool.finish(&id)?),
    }
}

fn persist_spool_directories(inbox: &Path) -> io::Result<()> {
    // Persist the directory entries as well as their contents before an ack.
    // Stop after the first parent outside the receiver user's directory tree.
    for directory in inbox.ancestors() {
        let file = File::open(directory)?;
        file.sync_all()?;
        if file.metadata()?.uid() != crate::relay::peer::current_uid() {
            break;
        }
    }
    Ok(())
}

fn stopped_lease(root: &Path) -> Result<File> {
    let lease = lock_file(&root.join("receiver.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lease).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            SafeError("The Muse hook receiver is already running.".into()).into()
        } else {
            anyhow::Error::from(error)
        }
    })?;
    Ok(lease)
}

fn running(root: &Path) -> io::Result<bool> {
    let lease = lock_file(&root.join("receiver.lock"))?;
    match fs2::FileExt::try_lock_exclusive(&lease) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(error),
    }
}

fn start(root: &Path) -> Result<()> {
    let executable = std::env::current_exe()?;
    let arguments = [
        "muse-hooks".into(),
        "serve".into(),
        "--state-dir".into(),
        root.into(),
    ];
    // No hook environment or connector credential is inherited. The receiver
    // opens its own private device session after it takes the process lease.
    crate::relay::detach::start(
        None,
        &executable,
        &arguments,
        &root.join("receiver.log"),
        root,
        &Default::default(),
    )
    .map_err(|_| SafeError("Could not start the Muse hook receiver.".into()))?;
    Ok(())
}

async fn sign_in(path: PathBuf, identity: Identity, replace_receiver: bool) -> Result<()> {
    if !crate::relay::store::is_uuid(&identity.workspace_id)
        || !crate::relay::store::is_uuid(&identity.grant_id)
        || identity.agent_id.is_empty()
        || identity.agent_id.len() > 128
        || !identity
            .agent_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(SafeError(
            "Use workspace_id, grant_id and agent_id from relay_events_status.hooks_identity."
                .into(),
        )
        .into());
    }
    let previous = path
        .try_exists()?
        .then(|| Config::read(&path))
        .transpose()?;
    if previous
        .as_ref()
        .is_some_and(|config| config.identity != identity)
    {
        return Err(SafeError(
            "This spool belongs to another Muse OAuth inbox. Choose a fresh --state-dir.".into(),
        )
        .into());
    }
    let device = DeviceLogin::begin(crate::relay::links::built_in_site_url(), None)
        .await
        .map_err(|error| SafeError(error.to_string()))?;
    let approval = device
        .verification_url_complete
        .as_ref()
        .unwrap_or(&device.verification_url);
    eprintln!("Approve this Muse receiver at {approval}");
    if let Some(code) = &device.user_code {
        eprintln!("Check this code: {code}");
    }
    // Send the link to the foreground caller before waiting for approval.
    io::stderr().flush()?;
    let session = device
        .poll()
        .await
        .map_err(|error| SafeError(error.to_string()))?;
    let config = Config {
        identity,
        install_id: previous
            .map(|old| old.install_id)
            .unwrap_or_else(random_uuid),
        session,
    };
    let cloud = Cloud::new(path.clone(), config);
    let binding = cloud.describe().await.map_err(safe_cloud)?;
    cloud.save().await?;
    if replace_receiver {
        cloud.call("replace", &[]).await.map_err(safe_cloud)?;
    }
    let marker = path.with_file_name("setup-required");
    if marker.try_exists()? {
        fs::remove_file(marker)?;
    }
    println!(
        "{}",
        json!({ "address": binding.address, "agent_id": binding.agent_id })
    );
    Ok(())
}

fn safe_cloud(error: CloudError) -> SafeError {
    SafeError(error.to_string())
}

fn status(root: &Path, value: &str) {
    let _ = write_atomic(&root.join("status"), value.as_bytes());
}

async fn serve(root: &Path, path: PathBuf, spool: &Spool<'_>) -> Result<()> {
    let config =
        Config::read(&path).map_err(|_| SafeError("Run muse-hooks sign-in first.".into()))?;
    let install_id = config.install_id.clone();
    let cloud = Arc::new(Cloud::new(path, config));
    status(root, "connecting");
    write_atomic(&root.join("pid"), std::process::id().to_string().as_bytes())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let binding = tokio::select! {
        binding = describe(root, &cloud) => Some(binding?),
        _ = terminate.recv() => None,
        _ = interrupt.recv() => None,
    };
    let Some(binding) = binding else {
        cloud.finish_refresh().await;
        return Ok(());
    };

    let base_url = validated_base_url(&binding.base_url)
        .ok_or_else(|| SafeError("Cloud supplied an invalid Relaycast origin.".into()))?;
    let workspace = WorkspaceScope::id(&base_url, &binding.relay_workspace_id, "Muse");
    let target = PushTarget {
        agent: binding.name.clone(),
        base_url,
        workspace,
        // Hosted minting keeps the agent token in Cloud. The agent id is
        // enough to key this process's in-memory node-token cache.
        token: Secret::new(binding.agent_id),
        machine_address: binding
            .address
            .split_once('@')
            .map(|(_, machine)| machine.to_owned()),
    };
    let (signals, mut watch) = mpsc::unbounded_channel();
    let context = PushContext::new(
        crate::VERSION.into(),
        "cloud".into(),
        PushTiming::default(),
        signals,
        Arc::new(RelaycastBackoff::default()),
    )
    .with_install_id(install_id);
    let mint = cloud.clone();
    let (invalid, mut invalidated) = mpsc::channel(1);
    let channel = PushChannel::spawn_with_hosted_mint(
        target,
        context,
        Arc::new(move || {
            let mint = mint.clone();
            let invalid = invalid.clone();
            Box::pin(async move {
                let value = mint.call("mint", &[]).await.map_err(|error| {
                    if cloud::needs_setup(&error) {
                        let _ = invalid.try_send(());
                    }
                    report_access_block(&error);
                    if !cloud::transient(&error) {
                        eprintln!("Muse receiver setup: {error}");
                    }
                    let status = match error {
                        CloudError::Status { status, .. } => status,
                        CloudError::Rejected => 401,
                        _ => 503,
                    };
                    relaycast::RelayError::api(
                        "muse_node_token",
                        "Muse node token unavailable",
                        status,
                    )
                })?;
                Ok(serde_json::from_value(value)?)
            })
        }),
    );
    let (queue, wake) = mpsc::channel(1);
    let mut drain = Box::pin(drain_wakes(&cloud, spool, wake));
    let mut reconnect = false;
    let setup_required = loop {
        tokio::select! {
            signal = watch.recv() => match signal {
                Some(PushSignal::Wake { .. }) => { let _ = queue.try_send(()); }
                Some(PushSignal::State { state, .. }) => status(root, match state {
                    PushState::Connecting => "connecting",
                    PushState::Live => "live",
                    PushState::Waiting { .. } => "reconnecting",
                }),
                None | Some(PushSignal::Stopped { .. }) => { reconnect = true; break false; }
                _ => {}
            },
            result = &mut drain => break result.is_err(),
            _ = invalidated.recv() => break true,
            _ = terminate.recv() => break false,
            _ = interrupt.recv() => break false,
        }
    };
    // Cancel any queue read waiting on the session mutex before joining the
    // refresh, so an unpolled waiter cannot hold up receiver shutdown.
    drop(drain);
    channel.stop().await;
    cloud.finish_refresh().await;
    if setup_required {
        write_atomic(&root.join("setup-required"), b"")?;
        return Err(SafeError("The Muse receiver needs a new device sign-in.".into()).into());
    }
    status(root, "stopped");
    if reconnect {
        return Err(SafeError("The Muse push channel stopped.".into()).into());
    }
    Ok(())
}

/// Prints a Cloudflare Access block's message once per receiver process.
/// The block is retried without a new sign-in (`cloud::transient`), and the
/// message names the service-token setting or Access policy to fix.
fn report_access_block(error: &CloudError) {
    static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if let CloudError::AccessBlocked(message) = error {
        if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!("Muse receiver: {message}");
        }
    }
}

async fn describe(root: &Path, cloud: &Cloud) -> Result<Binding> {
    let mut delay = Duration::from_secs(2);
    loop {
        match cloud.describe().await {
            Ok(binding) => return Ok(binding),
            Err(error) if cloud::transient(&error) => {
                report_access_block(&error);
                status(root, "cloud-unavailable");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(60));
            }
            Err(error) => {
                write_atomic(&root.join("setup-required"), b"")?;
                return Err(safe_cloud(error).into());
            }
        }
    }
}

async fn drain_wakes(cloud: &Cloud, spool: &Spool<'_>, mut wake: mpsc::Receiver<()>) -> Result<()> {
    while wake.recv().await.is_some() {
        let mut delay = Duration::from_secs(2);
        loop {
            match drain_queue(cloud, spool).await {
                Ok(()) => break,
                Err(error)
                    if error
                        .downcast_ref::<CloudError>()
                        .is_some_and(cloud::needs_setup) =>
                {
                    return Err(error)
                }
                Err(error)
                    if error
                        .downcast_ref::<CloudError>()
                        .is_some_and(|e| !cloud::transient(e)) =>
                {
                    eprintln!(
                        "Muse queue refused. Check the approved inbox and its delivery settings."
                    );
                    break;
                }
                // Access is retried like an outage, but its own message
                // (once) says which setting to fix.
                Err(error)
                    if matches!(
                        error.downcast_ref::<CloudError>(),
                        Some(CloudError::AccessBlocked(_))
                    ) =>
                {
                    if let Some(error) = error.downcast_ref::<CloudError>() {
                        report_access_block(error);
                    }
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(60));
                }
                Err(_) => {
                    eprintln!(
                        "Muse queue could not be saved or acknowledged. Retrying the pending wake."
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(60));
                }
            }
        }
    }
    Ok(())
}

async fn drain_queue(cloud: &Cloud, spool: &Spool<'_>) -> Result<()> {
    loop {
        let messages: Vec<Message> = serde_json::from_value(cloud.call("queue", &[]).await?)?;
        let full = messages.len() == PAGE_SIZE;
        let mut delivery_ids = Vec::with_capacity(messages.len());
        for message in messages {
            delivery_ids.push(message.delivery_id.clone());
            spool.store(message)?;
        }
        if !delivery_ids.is_empty() {
            cloud.call("ack", &delivery_ids).await?;
        }
        if !full {
            return Ok(());
        }
    }
}
