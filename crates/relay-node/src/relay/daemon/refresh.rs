//! Workspace, integration defaults and automatic MCP setup refresh.
use super::*;

const ACCOUNT_MAINTENANCE_BUDGET: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
enum MaintenanceOutcome {
    Completed,
    Stopped,
    TimedOut,
}

async fn bounded_account_maintenance(
    core: &Core,
    maintenance: impl std::future::Future<Output = ()>,
) -> MaintenanceOutcome {
    let mut stopping = core.shutdown_requested();
    tokio::select! {
        biased;
        _ = async { drop(stopping.wait_for(|stop| *stop).await); } => MaintenanceOutcome::Stopped,
        result = tokio::time::timeout(ACCOUNT_MAINTENANCE_BUDGET, maintenance) => match result {
            Ok(()) => MaintenanceOutcome::Completed,
            Err(_) => MaintenanceOutcome::TimedOut,
        },
    }
}

pub(super) async fn run(core: Arc<Core>) -> std::result::Result<(), ()> {
    let mut ticks = tokio::time::interval(core.config.rediscover_every);
    // A slow verification delays the next refresh rather than queueing
    // missed ticks to fire back to back.
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stopping = core.shutdown_requested();
    let mut failed_pass = false;
    while !*stopping.borrow() {
        tokio::select! {
            _ = ticks.tick() => {},
            _ = stopping.changed() => break,
        }
        if *stopping.borrow() {
            break;
        }
        core.refresh_workspace().await;
        #[cfg(test)]
        if lifecycle_probe::refresh_workspace_finished(&core.store.path()) {
            core.request_shutdown();
        }
        // A cancelled workspace recovery is not permission to start the next
        // callback/pass after stop. Existing work still settles normally.
        if core.stopping() {
            break;
        }
        #[cfg(test)]
        lifecycle_probe::refresh_maintenance_started(&core.store.path());
        if let Some(account) = &core.plugins.account {
            match bounded_account_maintenance(&core, account.maintain()).await {
                MaintenanceOutcome::Completed => (),
                MaintenanceOutcome::Stopped => break,
                MaintenanceOutcome::TimedOut => {
                    core.hub
                        .activity(Level::Warning, "Periodic account maintenance timed out.");
                    failed_pass = true;
                }
            }
        }
        if core.stopping() {
            break;
        }
        // A tool installed since the last pass gets its integration default,
        // unless the relay CLI manages this core and chose the tools itself.
        let defaults = core.clone();
        #[cfg(test)]
        lifecycle_probe::refresh_submitted(&core.store.path());
        let pass = tokio::task::spawn_blocking(move || {
            defaults.reclaim_own_integrations();
            if defaults
                .integration_defaults
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                defaults.apply_integration_defaults();
            }
            if let Some(account) = &defaults.plugins.account {
                for warning in account.refresh_tools(&defaults) {
                    defaults
                        .hub
                        .activity(crate::relay::state::Level::Warning, warning);
                }
            }
        })
        .await;
        if let Err(error) = pass {
            // Do not print callback panic payloads or provider values. Retain
            // a payload-free failure for shutdown while allowing the next
            // tick to recover normal refresh service. An arbitrary panic
            // payload's destructor must not run here or during settlement.
            core.hub
                .activity(Level::Warning, "A periodic refresh pass failed.");
            failed_pass = true;
            if error.is_panic() {
                crate::relay::server::discard_panic_payload(error.into_panic());
            }
        }
    }
    if failed_pass {
        Err(())
    } else {
        Ok(())
    }
}

impl Core {
    /// Puts back this build's own relay-send pointer and session hooks when
    /// another process displaced them: on every rediscovery tick and when
    /// setup (`workspace.verify`) runs. Only this build's pointer file and
    /// hooks are written; another build's are never touched
    /// (`SettingsExtension::reclaim`, `ServingPath::reclaim_pointer`).
    pub fn reclaim_own_integrations(&self) {
        if let Some(send) = &self.plugins.relay_send {
            match send.serving.reclaim_pointer() {
                crate::relay::outbound::Reclaimed::Rewritten => self.hub.activity(
                    crate::relay::state::Level::Info,
                    "Another process had replaced this app's session socket pointer; it was put back.",
                ),
                crate::relay::outbound::Reclaimed::Failed => self.hub.activity(
                    crate::relay::state::Level::Warning,
                    "This app's session socket pointer could not be put back.",
                ),
                _ => {}
            }
        }
        for extension in &self.plugins.settings {
            extension.reclaim();
        }
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;
    use crate::relay::outbound::{Outbound, OutboundError, Request};
    use crate::relay::test_account::TestAccount;
    use crate::relay::usage::UsageEvent;
    use futures_util::future::BoxFuture;
    use serde_json::Value;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MaintainingAccount {
        inner: TestAccount,
        held: bool,
        entered: tokio::sync::Notify,
        cancelled: AtomicBool,
        completed: AtomicBool,
        tools: AtomicUsize,
    }
    impl AccountPlugin for MaintainingAccount {
        fn attach(&self, core: &Arc<Core>) {
            self.inner.attach(core);
        }
        fn run(&self) -> BoxFuture<'static, ()> {
            self.inner.run()
        }
        fn shutdown(&self) -> BoxFuture<'_, ()> {
            self.inner.shutdown()
        }
        fn report(&self) -> Value {
            self.inner.report()
        }
        fn maintain(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                struct Cancelled<'a>(&'a AtomicBool);
                impl Drop for Cancelled<'_> {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                let _cancelled = Cancelled(&self.cancelled);
                self.entered.notify_one();
                if self.held {
                    std::future::pending::<()>().await;
                }
                self.completed.store(true, Ordering::SeqCst);
            })
        }
        fn recover_workspace_key<'a>(
            &'a self,
            refused: &'a Workspace,
            workspace_id: &'a str,
        ) -> BoxFuture<'a, Option<(Workspace, client::WorkspaceInfo)>> {
            self.inner.recover_workspace_key(refused, workspace_id)
        }
        fn agents_changed(&self, core: &Arc<Core>) {
            self.inner.agents_changed(core)
        }
        fn mcp_linked_at(&self, id: &str) -> Option<String> {
            self.inner.mcp_linked_at(id)
        }
        fn cloud_identity_sync(&self, core: &Core) -> Value {
            self.inner.cloud_identity_sync(core)
        }
        fn refresh_tools(&self, core: &Core) -> Vec<String> {
            self.tools.fetch_add(1, Ordering::SeqCst);
            self.inner.refresh_tools(core)
        }
        fn session_route<'a>(
            &'a self,
            outbound: &'a Outbound,
            pid: i32,
            uid: u32,
            request: &'a Request,
        ) -> Option<BoxFuture<'a, Result<Value, OutboundError>>> {
            self.inner.session_route(outbound, pid, uid, request)
        }
        fn site_url(&self) -> String {
            self.inner.site_url()
        }
        fn person_changed_settings(&self, changes: &serde_json::Map<String, Value>) {
            self.inner.person_changed_settings(changes)
        }
        fn record_usage(&self, event: UsageEvent) {
            self.inner.record_usage(event)
        }
        fn as_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
            self
        }
    }

    struct KeptHome(Option<tempfile::TempDir>);
    impl Drop for KeptHome {
        fn drop(&mut self) {
            if let Some(home) = self.0.take() {
                eprintln!(
                    "retained unsettled maintenance fixture: {}",
                    home.keep().display()
                );
            }
        }
    }
    struct StopOnDrop(Arc<Core>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.request_shutdown();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn n41_maintenance_timeout_is_pending_before_its_exact_deadline_and_then_drops_the_callback(
    ) {
        struct Cancelled(std::sync::Arc<AtomicBool>);
        impl Drop for Cancelled {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let home = tempfile::tempdir().unwrap();
        let (core, _signals) = lifecycle_probe::core(home.path(), Plugins::default());
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let callback = cancelled.clone();
        let (started_pending, early_pending, early_live, exact_timeout, dropped_on_timeout) = {
            let bounded = bounded_account_maintenance(&core, async move {
                let _cancelled = Cancelled(callback);
                std::future::pending::<()>().await;
            });
            tokio::pin!(bounded);
            let started_pending = futures_util::poll!(&mut bounded).is_pending();
            tokio::time::advance(Duration::from_millis(29_999)).await;
            let early_pending = started_pending && futures_util::poll!(&mut bounded).is_pending();
            let early_live = !cancelled.load(Ordering::SeqCst);
            tokio::time::advance(Duration::from_millis(1)).await;
            let exact_timeout = early_pending
                && matches!(
                    futures_util::poll!(&mut bounded),
                    std::task::Poll::Ready(MaintenanceOutcome::TimedOut)
                );
            (
                started_pending,
                early_pending,
                early_live,
                exact_timeout,
                cancelled.load(Ordering::SeqCst),
            )
        }; // Even a regressed pending future is owned and dropped before assertions.
        core.request_shutdown();
        assert!(
            started_pending && early_pending && early_live,
            "actual bounded helper remains pending before the independent30s deadline"
        );
        assert!(
            exact_timeout && dropped_on_timeout,
            "actual30s observation is TimedOut and has dropped the callback"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn n7_periodic_account_maintenance_cancels_on_stop_and_deadline() {
        assert_eq!(ACCOUNT_MAINTENANCE_BUDGET, Duration::from_secs(30));
        for phase in ["stop", "deadline", "complete"] {
            let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
            let account = Arc::new(MaintainingAccount {
                inner: TestAccount::new(),
                held: phase != "complete",
                entered: tokio::sync::Notify::new(),
                cancelled: AtomicBool::new(false),
                completed: AtomicBool::new(false),
                tools: AtomicUsize::new(0),
            });
            let mut plugins = Plugins::default();
            plugins.account = Some(account.clone());
            let (core, _signals) = lifecycle_probe::core(home.0.as_ref().unwrap().path(), plugins);
            let _stop = StopOnDrop(core.clone());
            let running = core.clone();
            let mut runner = tokio::spawn(async move { run(running).await });
            let entered =
                lifecycle_probe::within(Duration::from_secs(5), account.entered.notified())
                    .await
                    .is_ok();
            let pending_on_entry = !runner.is_finished();
            let mut cancelled_early = false;
            let mut deadline_cancelled = false;
            let mut completed_tools = false;
            if entered && phase == "deadline" {
                // Independent contract: changing the production constant must fail.
                tokio::time::advance(Duration::from_millis(29_999)).await;
                tokio::task::yield_now().await;
                cancelled_early = account.cancelled.load(Ordering::SeqCst);
                tokio::time::advance(Duration::from_millis(1)).await;
                deadline_cancelled = lifecycle_probe::within(Duration::from_secs(5), async {
                    while !account.cancelled.load(Ordering::SeqCst) {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_ok();
            } else if entered && phase == "complete" {
                completed_tools = lifecycle_probe::within(Duration::from_secs(5), async {
                    while account.tools.load(Ordering::SeqCst) == 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_ok();
            }
            core.request_shutdown();
            let (timely, result) =
                lifecycle_probe::joined_within(Duration::from_secs(5), &mut runner).await;
            let normal_settlement = matches!(&result, Ok(Ok(_)));
            let aborted = if result.is_err() {
                runner.abort();
                Some(lifecycle_probe::joined_within(Duration::from_secs(2), &mut runner).await)
            } else {
                None
            };
            let dropped = account.cancelled.load(Ordering::SeqCst);
            let completed = account.completed.load(Ordering::SeqCst);
            let tools = account.tools.load(Ordering::SeqCst);
            if normal_settlement {
                drop(home.0.take());
            }
            // Assertions follow finite shutdown/join. Aborting a caller is
            // not completion proof for any independently running callback.
            assert!(
                entered && pending_on_entry,
                "actual maintenance future reached its held/complete boundary"
            );
            assert!(
                timely && normal_settlement,
                "runner must settle normally: {result:?}; abort cleanup: {aborted:?}"
            );
            assert_eq!(
                result.unwrap().unwrap(),
                if phase == "deadline" { Err(()) } else { Ok(()) }
            );
            assert!(dropped, "owned future dropped before runner settled");
            assert_eq!(completed, phase == "complete");
            if phase == "deadline" {
                assert!(
                    !cancelled_early && deadline_cancelled,
                    "original 29.999/30-second boundary"
                );
            }
            if phase == "complete" {
                assert!(completed_tools);
            }
            if phase == "stop" {
                assert_eq!(tools, 0, "no next callback after stop");
            }
        }
    }
}
