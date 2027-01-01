//! Foreground receive-only daemon loop for a hosted muse.ai inbox.
use super::cloud::{self, Binding, Cloud, Config};
use super::spool::{Message, Spool};
use crate::platform::fs::write_atomic;
use crate::relay::backoff::{RelaycastBackoff, WorkspaceScope};
use crate::relay::cloud_session::CloudError;
use crate::relay::daemon::SafeError;
use crate::relay::push::{PushChannel, PushContext, PushSignal, PushState, PushTarget, PushTiming};
use crate::relay::workspace::{validated_base_url, Secret};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::mpsc;

const PAGE_SIZE: usize = 100;

pub(super) fn safe_cloud(error: CloudError) -> SafeError {
    SafeError(error.to_string())
}

fn status(root: &Path, value: &str) {
    let _ = write_atomic(&root.join("status"), value.as_bytes());
}

fn build_push_target(binding: &Binding) -> Result<PushTarget> {
    let base_url = validated_base_url(&binding.base_url)
        .ok_or_else(|| SafeError("Cloud supplied an invalid Relaycast origin.".into()))?;
    let workspace = WorkspaceScope::id(&base_url, &binding.relay_workspace_id, "Muse");
    Ok(PushTarget {
        agent: binding.name.clone(),
        base_url,
        workspace,
        // Hosted minting keeps the agent token in Cloud. The agent id is
        // enough to key this process's in-memory node-token cache.
        token: Secret::new(binding.agent_id.clone()),
        machine_address: binding
            .address
            .split_once('@')
            .map(|(_, machine)| machine.to_owned()),
    })
}

async fn mint_node_token(
    mint: Arc<Cloud>,
    invalid: mpsc::Sender<()>,
) -> relaycast::Result<relaycast::types::DirectNodeToken> {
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
        relaycast::RelayError::api("muse_node_token", "Muse node token unavailable", status)
    })?;
    Ok(serde_json::from_value(value)?)
}

fn spawn_push_channel(
    target: PushTarget,
    install_id: String,
    cloud: Arc<Cloud>,
) -> (
    PushChannel,
    mpsc::UnboundedReceiver<PushSignal>,
    mpsc::Receiver<()>,
) {
    let (signals, watch) = mpsc::unbounded_channel();
    let context = PushContext::new(
        crate::version().into(),
        "cloud".into(),
        PushTiming::default(),
        signals,
        Arc::new(RelaycastBackoff::default()),
    )
    .with_install_id(install_id);
    let (invalid, invalidated) = mpsc::channel(1);
    let channel = PushChannel::spawn_with_hosted_mint(
        target,
        context,
        Arc::new(move || Box::pin(mint_node_token(cloud.clone(), invalid.clone()))),
    );
    (channel, watch, invalidated)
}

fn handle_push_signal(root: &Path, signal: Option<PushSignal>, queue: &mpsc::Sender<()>) -> bool {
    match signal {
        Some(PushSignal::Wake { .. }) => {
            let _ = queue.try_send(());
            false
        }
        Some(PushSignal::State { state, .. }) => {
            let label = match state {
                PushState::Connecting => "connecting",
                PushState::Live => "live",
                PushState::Waiting { .. } => "reconnecting",
            };
            status(root, label);
            false
        }
        None | Some(PushSignal::Stopped { .. }) => true,
        _ => false,
    }
}

async fn await_binding(
    root: &Path,
    cloud: &Cloud,
    terminate: &mut Signal,
    interrupt: &mut Signal,
) -> Result<Option<Binding>> {
    tokio::select! {
        binding = describe(root, cloud) => binding.map(Some),
        _ = terminate.recv() => Ok(None),
        _ = interrupt.recv() => Ok(None),
    }
}

async fn run_receiver_loop(
    root: &Path,
    cloud: &Cloud,
    spool: &Spool<'_>,
    watch: &mut mpsc::UnboundedReceiver<PushSignal>,
    invalidated: &mut mpsc::Receiver<()>,
    terminate: &mut Signal,
    interrupt: &mut Signal,
) -> (bool, bool) {
    let (queue, wake) = mpsc::channel(1);
    let mut drain = Box::pin(drain_wakes(cloud, spool, wake));
    let mut reconnect = false;
    let setup_required = loop {
        tokio::select! {
            signal = watch.recv() => if handle_push_signal(root, signal, &queue) {
                reconnect = true;
                break false;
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
    (setup_required, reconnect)
}

pub(super) async fn serve(root: &Path, path: PathBuf, spool: &Spool<'_>) -> Result<()> {
    let config =
        Config::read(&path).map_err(|_| SafeError("Run muse-hooks sign-in first.".into()))?;
    let install_id = config.install_id.clone();
    let cloud = Arc::new(Cloud::new(path, config));
    status(root, "connecting");
    write_atomic(&root.join("pid"), std::process::id().to_string().as_bytes())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let Some(binding) = await_binding(root, &cloud, &mut terminate, &mut interrupt).await? else {
        cloud.finish_refresh().await;
        return Ok(());
    };

    let target = build_push_target(&binding)?;
    let (channel, mut watch, mut invalidated) =
        spawn_push_channel(target, install_id, cloud.clone());
    let (setup_required, reconnect) = run_receiver_loop(
        root,
        &cloud,
        spool,
        &mut watch,
        &mut invalidated,
        &mut terminate,
        &mut interrupt,
    )
    .await;
    channel.stop().await;
    cloud.finish_refresh().await;
    finish_receiver(root, setup_required, reconnect)
}

fn finish_receiver(root: &Path, setup_required: bool, reconnect: bool) -> Result<()> {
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

enum DrainAction {
    Stop,
    Retry,
}

fn classify_drain_error(error: anyhow::Error) -> Result<DrainAction> {
    let Some(cloud_error) = error.downcast_ref::<CloudError>() else {
        eprintln!("Muse queue could not be saved or acknowledged. Retrying the pending wake.");
        return Ok(DrainAction::Retry);
    };
    if cloud::needs_setup(cloud_error) {
        return Err(error);
    }
    if !cloud::transient(cloud_error) {
        eprintln!("Muse queue refused. Check the approved inbox and its delivery settings.");
        return Ok(DrainAction::Stop);
    }
    // Access is retried like an outage, but its own message (once) says which
    // setting to fix.
    if matches!(cloud_error, CloudError::AccessBlocked(_)) {
        report_access_block(cloud_error);
    } else {
        eprintln!("Muse queue could not be saved or acknowledged. Retrying the pending wake.");
    }
    Ok(DrainAction::Retry)
}

async fn drain_wakes(cloud: &Cloud, spool: &Spool<'_>, mut wake: mpsc::Receiver<()>) -> Result<()> {
    while wake.recv().await.is_some() {
        let mut delay = Duration::from_secs(2);
        loop {
            match drain_queue(cloud, spool).await {
                Ok(()) => break,
                Err(error) => match classify_drain_error(error)? {
                    DrainAction::Stop => break,
                    DrainAction::Retry => {
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(60));
                    }
                },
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
