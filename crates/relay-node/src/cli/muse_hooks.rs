//! The standalone receive-only core for a hosted muse.ai inbox.
mod cloud;
mod receiver;
mod spool;

use self::cloud::{Cloud, Config, Identity};
use self::receiver::{safe_cloud, serve};
use self::spool::{lock_file, Spool};
use crate::platform::fs::{create_private_dir, write_atomic};
use crate::relay::cloud_login::DeviceLogin;
use crate::relay::daemon::SafeError;
use crate::relay::store::random_uuid;
use anyhow::Result;
use clap::{Args, Subcommand};
use serde_json::json;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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

fn resolve_state_dir(state_dir: Option<PathBuf>) -> Result<PathBuf> {
    let root = state_dir
        .or_else(|| {
            crate::platform::home_dir().map(|home| home.join(".local/state/agent-relay/muse-hooks"))
        })
        .ok_or_else(|| SafeError("Muse hooks needs a home or --state-dir.".into()))?;
    let root = std::path::absolute(root)?;
    create_private_dir(&root)?;
    Ok(root)
}

pub(super) fn run(command: Command) -> Result<()> {
    let root = resolve_state_dir(command.state_dir)?;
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
            let identity = Identity {
                workspace_id: workspace,
                grant_id: grant,
                agent_id,
            };
            run_sign_in(&root, &inbox, config, identity, replace_receiver)
        }
        Action::Serve => run_serve(&root, &inbox, config, &spool),
        Action::Disconnect => run_disconnect(&root, config),
        Action::Tick => run_tick(&root, &config, &spool),
        Action::Status => run_status(&root, &config, &spool),
        Action::Take => run_take(&spool),
        Action::Finish { id } => Ok(spool.finish(&id)?),
    }
}

fn run_sign_in(
    root: &Path,
    inbox: &Path,
    config: PathBuf,
    identity: Identity,
    replace_receiver: bool,
) -> Result<()> {
    let _lease = stopped_lease(root)?;
    persist_spool_directories(inbox)?;
    tokio::runtime::Runtime::new()?.block_on(sign_in(config, identity, replace_receiver))
}

fn run_serve(root: &Path, inbox: &Path, config: PathBuf, spool: &Spool<'_>) -> Result<()> {
    let _lease = stopped_lease(root)?;
    persist_spool_directories(inbox)?;
    tokio::runtime::Runtime::new()?.block_on(serve(root, config, spool))
}

fn run_disconnect(root: &Path, config: PathBuf) -> Result<()> {
    let _lease = stopped_lease(root)?;
    let saved = Config::read(&config)?;
    let cloud = Cloud::new(config, saved);
    tokio::runtime::Runtime::new()?
        .block_on(cloud.call("disconnect", &[]))
        .map_err(safe_cloud)?;
    write_atomic(&root.join("setup-required"), b"")?;
    Ok(())
}

fn run_tick(root: &Path, config: &Path, spool: &Spool<'_>) -> Result<()> {
    if config.is_file() && !root.join("setup-required").is_file() && !running(root)? {
        if let Err(error) = start(root) {
            eprintln!("{error}");
        }
    }
    let word = if spool.has_pending()? {
        "wake"
    } else {
        "silent"
    };
    println!("{word}");
    Ok(())
}

fn run_status(root: &Path, config: &Path, spool: &Spool<'_>) -> Result<()> {
    let active = running(root)?;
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
        json!({
            "configured": config.is_file(),
            "running": active,
            "pending": spool.has_pending()?,
            "transport": transport,
            "pid": pid
        })
    );
    Ok(())
}

fn run_take(spool: &Spool<'_>) -> Result<()> {
    if let Some(message) = spool.take()? {
        println!("{}", serde_json::to_string(&message)?);
    }
    Ok(())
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

fn validate_identity(identity: &Identity) -> Result<()> {
    let valid_agent = !identity.agent_id.is_empty()
        && identity.agent_id.len() <= 128
        && identity
            .agent_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    if !crate::relay::store::is_uuid(&identity.workspace_id)
        || !crate::relay::store::is_uuid(&identity.grant_id)
        || !valid_agent
    {
        return Err(SafeError(
            "Use workspace_id, grant_id and agent_id from relay_events_status.hooks_identity."
                .into(),
        )
        .into());
    }
    Ok(())
}

async fn prompt_device_login() -> Result<crate::relay::store::CloudSession> {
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
    Ok(device
        .poll()
        .await
        .map_err(|error| SafeError(error.to_string()))?)
}

async fn finish_sign_in(path: PathBuf, config: Config, replace_receiver: bool) -> Result<()> {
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

async fn sign_in(path: PathBuf, identity: Identity, replace_receiver: bool) -> Result<()> {
    validate_identity(&identity)?;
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
    let session = prompt_device_login().await?;
    let install_id = previous
        .map(|old| old.install_id)
        .unwrap_or_else(random_uuid);
    let config = Config {
        identity,
        install_id,
        session,
    };
    finish_sign_in(path, config, replace_receiver).await
}
