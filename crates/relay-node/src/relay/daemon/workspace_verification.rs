//! Verifying discovered workspaces and recovering refused account keys.

use super::*;

const WORKSPACE_RECOVERY_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
enum RecoveryOutcome {
    Completed(Option<(Workspace, client::WorkspaceInfo)>),
    Interrupted,
}

/// Bound only the existing account recovery await, without changing its
/// credential scope or detaching work from the owned caller.
async fn bounded_workspace_recovery(
    core: &Core,
    recovery: impl std::future::Future<Output = Option<(Workspace, client::WorkspaceInfo)>>,
) -> RecoveryOutcome {
    let mut stopping = core.shutdown_requested();
    let deadline = tokio::time::Instant::now() + WORKSPACE_RECOVERY_BUDGET;
    tokio::pin!(recovery);
    // Tokio timeout polls its inner future first. Check both sides of that
    // poll so a late-ready callback cannot pass the absolute deadline.
    let observed = std::future::poll_fn(|cx| {
        if tokio::time::Instant::now() >= deadline {
            return std::task::Poll::Ready(Err(()));
        }
        match std::future::Future::poll(recovery.as_mut(), cx) {
            std::task::Poll::Ready(value) => {
                std::task::Poll::Ready(if tokio::time::Instant::now() < deadline {
                    Ok(value)
                } else {
                    Err(())
                })
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    });
    tokio::select! {
        biased;
        _ = async { drop(stopping.wait_for(|stop| *stop).await); } => RecoveryOutcome::Interrupted,
        result = tokio::time::timeout_at(deadline, observed) => match result {
            // A callback may itself request shutdown during its final poll.
            _ if core.stopping() => RecoveryOutcome::Interrupted,
            Ok(Ok(completed)) => RecoveryOutcome::Completed(completed),
            _ => RecoveryOutcome::Interrupted,
        },
    }
}

// Called only with the credential mutex held: status belongs to this same
// local discovery snapshot. No ID means no automatic replacement authority.
// Preserve a legacy/pasted status-known ID only while origin/IDs agree.
fn captured_workspace_recovery_id(
    workspace: &Workspace,
    status: &WorkspaceStatus,
) -> Option<String> {
    if status.base_url.as_deref() != Some(workspace.base_url.as_str())
        || matches!((&workspace.workspace_id,&status.workspace_id),(Some(a),Some(b)) if a!=b)
    {
        return None;
    }
    workspace
        .workspace_id
        .clone()
        .or_else(|| status.workspace_id.clone())
}

impl Core {
    /// The Relaycast workspace id (`rw_…`) of the current key: the one its
    /// source records, else the one Relaycast reported when this key was
    /// verified. `None` until a verified id is known. Probe-owned bindings
    /// are minted for and checked against this id.
    pub fn verified_workspace_id(&self) -> Option<String> {
        let workspace = self.workspace()?;
        if let Some(id) = workspace.workspace_id {
            return Some(id);
        }
        let status = self.status().workspace;
        (status.verification == Verification::Verified
            && status.base_url.as_deref() == Some(workspace.base_url.as_str()))
        .then_some(status.workspace_id)
        .flatten()
    }

    /// Asks Relaycast which workspace the key belongs to.
    pub async fn verify_workspace(&self) -> Result<WorkspaceStatus, RpcError> {
        self.verify_workspace_with_identity()
            .await
            .map(|(status, _)| status)
    }

    /// Internal migration proof: only this exact credential's successful
    /// publication carries identity. A fallback snapshot grants no proof.
    pub(super) async fn verify_workspace_with_identity(
        &self,
    ) -> Result<(WorkspaceStatus, Option<Workspace>), RpcError> {
        let (mut workspace, captured_recovery_id) = {
            let current = self.workspace.lock().unwrap();
            let workspace = current.clone().ok_or_else(|| {
                RpcError::new(
                    ErrorKind::NotSignedIn,
                    "No Agent Relay workspace key was found.",
                )
            })?;
            let expected = captured_workspace_recovery_id(&workspace, &self.status().workspace);
            (workspace, expected)
        };
        if workspace.is_gate_only() {
            return self.verify_gate_workspace(&workspace).await;
        }
        let scope = self.relaycast_scope(&workspace.base_url, &workspace.key);
        if !self.relaycast_poll_allowed(&scope) {
            return Err(RpcError::new(
                ErrorKind::RateLimited,
                "Agent Relay workspace checks are paused while its request limit recovers.",
            ));
        }
        let mut result = client::workspace_info(&workspace).await;
        let mut recovery_interrupted = false;
        self.observe_relaycast_result(&scope, &result);
        // A refused node credential is revoked or expired at Control; it is
        // not an account key, so there is nothing to recover.
        if !workspace.node_scoped()
            && result
                .as_ref()
                .err()
                .is_some_and(crate::relay::node_credential::rejects_credential)
        {
            if let (Some(account), Some(expected_id)) =
                (&self.plugins.account, captured_recovery_id)
            {
                match bounded_workspace_recovery(
                    self,
                    // Construct the account callback only if recovery is
                    // polled: construction itself may start owned work.
                    async {
                        // Recheck just before constructing the callback, but
                        // never pass a newer status ID alongside the refused
                        // credential. Account installation retains its own CAS.
                        let current = {
                            let current = self.workspace.lock().unwrap();
                            current.as_ref() == Some(&workspace)
                                && captured_workspace_recovery_id(
                                    &workspace,
                                    &self.status().workspace,
                                )
                                .as_deref()
                                    == Some(expected_id.as_str())
                        };
                        if !current {
                            return None;
                        }
                        account
                            .recover_workspace_key(&workspace, &expected_id)
                            .await
                    },
                )
                .await
                {
                    RecoveryOutcome::Completed(Some((replacement, info))) => {
                        workspace = replacement;
                        result = Ok(info);
                    }
                    RecoveryOutcome::Completed(None) => {}
                    RecoveryOutcome::Interrupted => {
                        // Only interrupted account-owned recovery is retryable;
                        // a pasted key or node credential gains no new retry.
                        recovery_interrupted =
                            workspace.source == workspace::WorkspaceSource::Cloud;
                    }
                }
            }
        }
        let checked_at_ms = Some(now_ms());
        match result {
            Ok(info) => {
                let status = self.update_current_workspace(Some(&workspace), |status| {
                    status.workspace.verification = Verification::Verified;
                    status.workspace.workspace_id = Some(info.id.clone());
                    status.workspace.workspace_name = Some(info.name.clone());
                    status.workspace.workspace_plan = info.plan.clone();
                    status.workspace.checked_at_ms = checked_at_ms;
                });
                Ok(match status {
                    Some(published) => (published.workspace, Some(workspace)),
                    None => (self.status().workspace, None),
                })
            }
            Err(error) => {
                let (mapped, verification) = if recovery_interrupted {
                    (
                        RpcError::new(
                            ErrorKind::RelaycastUnreachable,
                            "Account workspace-key recovery did not finish; a later refresh will try again.",
                        ),
                        Verification::Unreachable,
                    )
                } else {
                    (
                        RpcError::from_relaycast_for(workspace.kind(), &error),
                        verification_after(workspace.kind(), &error),
                    )
                };
                let published = self.update_current_workspace(Some(&workspace), |status| {
                    status.workspace.verification = verification;
                    status.workspace.checked_at_ms = checked_at_ms;
                });
                if published.is_none() {
                    return Ok((self.status().workspace, None));
                }
                self.hub.activity(Level::Warning, mapped.message.clone());
                Err(mapped)
            }
        }
    }

    /// A gate-only workspace has no key to check: relaygate serves no
    /// workspace read, and its agents enrol with the desktop's device token
    /// instead. Control named the gate and the workspace when it resolved
    /// the account, so the workspace is verified while that device token is
    /// at hand, and not signed in without it. Nothing is sent, and no
    /// account key is recovered.
    async fn verify_gate_workspace(
        &self,
        workspace: &crate::relay::workspace::Workspace,
    ) -> Result<(WorkspaceStatus, Option<Workspace>), RpcError> {
        let signed_in = self.device_token().await;
        let checked_at_ms = Some(now_ms());
        // Decided in the same update as it is written: a rediscovery (a
        // sign-out) published since is never overwritten with this answer.
        let still_shown = |status: &crate::relay::state::Status| {
            status.workspace.base_url.as_deref() == Some(workspace.base_url.as_str())
        };
        match signed_in {
            Ok(_) => {
                let status = self.update_current_workspace(Some(workspace), |status| {
                    if !still_shown(status) {
                        return;
                    }
                    status.workspace.verification = Verification::Verified;
                    if let Some(id) = &workspace.workspace_id {
                        status.workspace.workspace_id = Some(id.clone());
                    }
                    status.workspace.checked_at_ms = checked_at_ms;
                });
                Ok(match status {
                    Some(published) => (published.workspace, Some(workspace.clone())),
                    None => (self.status().workspace, None),
                })
            }
            Err(error) => {
                let published = self.update_current_workspace(Some(workspace), |status| {
                    if !still_shown(status) {
                        return;
                    }
                    status.workspace.verification = Verification::Pending;
                    status.workspace.checked_at_ms = checked_at_ms;
                });
                if published.is_none() {
                    return Ok((self.status().workspace, None));
                }
                self.hub.activity(Level::Warning, error.message.clone());
                Err(error)
            }
        }
    }

    /// Serialize the captured-key check with publication. Workspace writers
    /// take this same mutex; lock order is workspace, then Hub status, and no
    /// await or account callback runs while either lock is retained.
    fn update_current_workspace(
        &self,
        expected: Option<&Workspace>,
        change: impl FnOnce(&mut crate::relay::state::Status),
    ) -> Option<crate::relay::state::Status> {
        let current = self.workspace.lock().unwrap();
        if current.as_ref() != expected {
            return None;
        }
        Some(self.hub.update(change))
    }

    /// Records the workspace discovery found now, keeping the plan Cloud
    /// reported when it is still this workspace's.
    pub(crate) fn publish_rediscovered_workspace(&self, found: Option<&Workspace>) {
        self.update_current_workspace(found, |status| {
            status.workspace = WorkspaceStatus::discovered(found).keeping_plan_of(&status.workspace)
        });
    }

    /// When Relaycast refuses the current workspace key (a read or a
    /// write), marks it for a safe verification on the next refresh pass,
    /// which recovers a rotated account key. Never replays the failed call
    /// and never recovers a different source or credential.
    pub(crate) fn schedule_verification_after_refusal(
        &self,
        workspace: &WorkspaceScope,
        error: &relaycast::RelayError,
    ) {
        if !crate::relay::node_credential::rejects_credential(error) {
            return;
        }
        let Some(current) = self.workspace().filter(|current| {
            self.relaycast_scope(&current.base_url, &current.key)
                .same_credentials(workspace)
        }) else {
            return;
        };
        self.update_current_workspace(Some(&current), |status| {
            if status.workspace.base_url.as_deref() == Some(&current.base_url) {
                status.workspace.verification = Verification::Pending;
            }
        });
    }
}

/// What a failed workspace check says of a credential of `kind`. Rejected
/// when the credential itself was refused ([`rejects`]), so the operator is
/// asked for another. A 403 that does not reject a node-scoped credential (a
/// suspended workspace, a node another owner holds, as Relaycast judged
/// them) leaves it `Pending`: neither a credential to replace nor an
/// unreachable Relaycast; the activity log and the error carry Relaycast's
/// status, code and message ([`RpcError::from_relaycast_for`]), and the next
/// refresh asks again. Anything else is `Unreachable`.
///
/// [`rejects`]: crate::relay::node_credential::rejects
fn verification_after(
    kind: crate::relay::workspace::KeyKind,
    error: &relaycast::RelayError,
) -> Verification {
    if crate::relay::node_credential::rejects(kind, error) {
        Verification::Rejected
    } else if kind == crate::relay::workspace::KeyKind::NodeScoped && error.status() == Some(403) {
        Verification::Pending
    } else {
        Verification::Unreachable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::workspace::KeyKind;
    use relaycast::RelayError;

    fn api(status: u16, code: &str) -> RelayError {
        RelayError::api(code, "synthetic", status)
    }

    /// A workspace key in a suspended workspace is rejected, as today.
    #[test]
    fn a_suspended_workspace_rejects_a_workspace_key() {
        let kind = KeyKind::Workspace;
        let suspended = api(403, "workspace_suspended");
        assert_eq!(verification_after(kind, &suspended), Verification::Rejected);
        assert_eq!(
            verification_after(kind, &api(401, "unauthorized")),
            Verification::Rejected
        );
        assert_eq!(
            verification_after(kind, &api(502, "bad_gateway")),
            Verification::Unreachable
        );
    }

    /// A node credential in a suspended workspace is not rejected: the
    /// broker passed Relaycast's 403 through, which judges the workspace.
    #[test]
    fn a_suspended_workspace_leaves_a_node_credential_pending() {
        let kind = KeyKind::NodeScoped;
        let suspended = api(403, "workspace_suspended");
        assert_eq!(verification_after(kind, &suspended), Verification::Pending);
        assert_eq!(
            verification_after(kind, &api(403, "node_mismatch")),
            Verification::Pending
        );
        assert_eq!(
            verification_after(kind, &api(401, "token_invalid")),
            Verification::Rejected
        );
        assert_eq!(
            verification_after(kind, &api(502, "relaycast_unavailable")),
            Verification::Unreachable
        );
    }
}

#[cfg(test)]
mod recovery_ownership_tests {
    #[tokio::test(start_paused = true)]
    async fn n46_recovery_rejects_ready_values_observed_after_the_absolute_deadline() {
        use std::future::Future as _;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use std::task::Poll;
        for phase in ["on-time", "expired-before-poll", "expires-in-poll"] {
            let home = tempfile::tempdir().unwrap();
            let (core, _signals) =
                crate::relay::daemon::lifecycle_probe::core(home.path(), Plugins::default());
            let polls = AtomicUsize::new(0);
            let ready = std::cell::Cell::new(phase != "expired-before-poll");
            let began = tokio::time::Instant::now();
            let callback = std::future::poll_fn(|cx| {
                polls.fetch_add(1, AtomicOrdering::SeqCst);
                if phase == "expires-in-poll" {
                    // advance changes the paused clock before yielding. Return
                    // Ready from that same callback poll to exercise the
                    // post-poll fence, independently of the timeout's timer.
                    let advance = tokio::time::advance(std::time::Duration::from_secs(31));
                    tokio::pin!(advance);
                    let _ = advance.as_mut().poll(cx);
                }
                if ready.get() {
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                }
            });
            let (initial_pending, result) = {
                let bounded = bounded_workspace_recovery(&core, callback);
                tokio::pin!(bounded);
                if phase == "expired-before-poll" {
                    let pending = futures_util::poll!(&mut bounded).is_pending();
                    ready.set(true);
                    tokio::time::advance(std::time::Duration::from_secs(30)).await;
                    (pending, bounded.await)
                } else {
                    (false, bounded.await)
                }
            };
            let elapsed = tokio::time::Instant::now() - began;
            core.request_shutdown();
            assert_eq!(
                polls.load(AtomicOrdering::SeqCst),
                1,
                "{phase}: never repoll an expired callback"
            );
            if phase == "on-time" {
                assert_eq!(elapsed, std::time::Duration::ZERO);
                assert_eq!(result, RecoveryOutcome::Completed(None));
            } else {
                assert!(elapsed >= std::time::Duration::from_secs(30));
                assert_eq!(
                    result,
                    RecoveryOutcome::Interrupted,
                    "{phase}: a late Ready is not completion"
                );
                assert_eq!(initial_pending, phase == "expired-before-poll");
            }
        }
    }

    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    #[tokio::test(start_paused = true)]
    async fn a_pending_recovery_releases_its_real_owned_writer_on_deadline_or_stop() {
        use crate::relay::daemon::lifecycle_probe::{core, joined_within, within};
        assert_eq!(
            WORKSPACE_RECOVERY_BUDGET,
            std::time::Duration::from_secs(30),
            "independent recovery deadline contract, before any scheduling observation"
        );
        for stop in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let (core, _signals) = core(home.path(), Plugins::default());
            let entered = Arc::new(tokio::sync::Notify::new());
            let dropped = Arc::new(AtomicBool::new(false));
            let entered_by_callback = entered.clone();
            let was_dropped = dropped.clone();
            // Prevent automatic virtual-time advancement from admission
            // through the exact boundary observation below.
            let keep_runnable = Arc::new(AtomicBool::new(true));
            let runnable = keep_runnable.clone();
            let observer = tokio::spawn(async move {
                while runnable.load(Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
            });
            let recovery_started_at = tokio::time::Instant::now();
            let owned = core.clone();
            let mut task = core.spawn_owned_write(async move {
                bounded_workspace_recovery(&owned, async move {
                    let _guard = Dropped(was_dropped);
                    entered_by_callback.notify_one();
                    std::future::pending::<Option<(Workspace, client::WorkspaceInfo)>>().await
                })
                .await
            });
            let actually_entered = within(std::time::Duration::from_secs(1), entered.notified())
                .await
                .is_ok();
            let draining = core.blocking_writes_stopped();
            tokio::pin!(draining);
            let owned_before = futures_util::poll!(&mut draining).is_pending();
            let mut pending_before_deadline = true;
            if stop {
                core.request_shutdown();
            } else {
                tokio::time::advance(std::time::Duration::from_millis(29_999)).await;
                tokio::task::yield_now().await;
                pending_before_deadline = !task.is_finished() && !dropped.load(Ordering::Acquire);
                tokio::time::advance(std::time::Duration::from_millis(1)).await;
            }
            let (on_time, result) =
                joined_within(std::time::Duration::from_secs(1), &mut task).await;
            let observed_at_boundary = tokio::time::Instant::now();
            // Only Err means still pending: a late observed value is already
            // consumed and must never be polled as a JoinHandle again.
            let cleanup_settled = if result.is_err() {
                task.abort();
                let (_, settled) =
                    joined_within(std::time::Duration::from_secs(1), &mut task).await;
                settled.is_ok()
            } else {
                true
            };
            keep_runnable.store(false, Ordering::Release);
            observer.await.unwrap();
            let health = within(
                std::time::Duration::from_secs(1),
                core.blocking_writes_stopped(),
            )
            .await;
            assert!(actually_entered && owned_before && pending_before_deadline,
                "actual recovery owns its permit through just before the independent 30-second deadline");
            assert!(
                on_time,
                "owned recovery caller observed within its real wall deadline"
            );
            if !stop {
                assert_eq!(
                    observed_at_boundary,
                    recovery_started_at + std::time::Duration::from_secs(30),
                    "completion was observed at the independent 30-second deadline"
                );
            }
            assert!(
                cleanup_settled,
                "any still-pending async callback was joined"
            );
            assert!(
                matches!(result, Ok(Ok(RecoveryOutcome::Interrupted))),
                "stop={stop}: no new recovery authority"
            );
            assert!(
                dropped.load(Ordering::Acquire),
                "actual pending callback future dropped"
            );
            assert!(
                matches!(health, Ok(true)),
                "real writer permit released after callback stops"
            );
        }
    }
    #[tokio::test]
    async fn healthy_workspace_recovery_is_preserved_and_stopped_core_never_polls_it() {
        let home = tempfile::tempdir().unwrap();
        let (core, _signals) =
            crate::relay::daemon::lifecycle_probe::core(home.path(), Plugins::default());
        let replacement = Workspace {
            key: crate::relay::workspace::Secret::new("rk_fixture_replacement"),
            base_url: "https://relay.test".into(),
            workspace_id: Some("rw_fixture".into()),
            source: crate::relay::workspace::WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        };
        let info = client::WorkspaceInfo {
            id: "rw_fixture".into(),
            name: "fixture".into(),
            plan: None,
        };
        let expected = (replacement.clone(), info.clone());
        let recovered =
            bounded_workspace_recovery(&core, async { Some((replacement, info)) }).await;
        assert_eq!(recovered, RecoveryOutcome::Completed(Some(expected)));
        core.request_shutdown();
        let polled = Arc::new(AtomicBool::new(false));
        let observed = polled.clone();
        let rejected = bounded_workspace_recovery(&core, async move {
            observed.store(true, Ordering::Release);
            None
        })
        .await;
        assert!(
            matches!(rejected, RecoveryOutcome::Interrupted) && !polled.load(Ordering::Acquire)
        );
    }
}

// These real-HTTP controls reuse the Unix-only protected sender fixture.
// The platform-independent recovery ownership controls above remain universal.

#[cfg(test)]
pub(super) mod discovery_publication_probe {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    type Entry = (Arc<()>, mpsc::Sender<()>);
    fn entries() -> &'static Mutex<HashMap<PathBuf, Entry>> {
        static ENTRIES: OnceLock<Mutex<HashMap<PathBuf, Entry>>> = OnceLock::new();
        ENTRIES.get_or_init(Default::default)
    }
    pub(super) struct Guard(PathBuf, Arc<()>);
    impl Drop for Guard {
        fn drop(&mut self) {
            let mut held = entries().lock().unwrap();
            if held
                .get(&self.0)
                .is_some_and(|(identity, _)| Arc::ptr_eq(identity, &self.1))
            {
                held.remove(&self.0);
            }
        }
    }
    pub(super) fn once(path: &Path) -> (Guard, mpsc::Receiver<()>) {
        let (sender, receiver) = mpsc::channel();
        let identity = Arc::new(());
        let inserted = {
            let mut held = entries().lock().unwrap();
            match held.entry(path.into()) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert((identity.clone(), sender));
                    true
                }
                std::collections::hash_map::Entry::Occupied(_) => false,
            }
        };
        // Preserve the original witness and never poison its registry lock.
        assert!(inserted, "duplicate exact discovery-publication probe");
        (Guard(path.into(), identity), receiver)
    }
    pub(in crate::relay::daemon) fn entered(path: &Path) {
        let entry = entries().lock().unwrap().remove(path);
        if let Some((_, sender)) = entry {
            let _ = sender.send(());
        }
    }

    #[test]
    fn n47_duplicate_discovery_probe_keeps_original_and_later_identity_usable() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("state.json");
        let (original, receiver) = once(&path);
        let duplicate = std::panic::catch_unwind(|| once(&path));
        let rejected = duplicate.is_err();
        if let Err(payload) = duplicate {
            crate::relay::server::discard_panic_payload(payload);
        }
        entered(&path);
        let original_received = receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .is_ok();
        let (later, later_receiver) = once(&path);
        drop(original); // an obsolete guard cannot remove the new identity
        entered(&path);
        let later_received = later_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .is_ok();
        drop(later);
        assert!(rejected && original_received && later_received);
    }
}

#[cfg(all(test, unix))]
mod recovery_retry_tests {
    use super::*;
    use crate::relay::daemon::lifecycle_probe::{joined_within, within};
    use crate::relay::op_sender::http::tests::{fake_engine, OwnedEngineSeen};
    use crate::relay::outbound::{Outbound, OutboundError, Request};
    use crate::relay::test_account::TestAccount;
    use crate::relay::usage::UsageEvent;
    use crate::relay::workspace::{Secret, WorkspaceSource};
    use futures_util::future::BoxFuture;
    use serde_json::Value;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    };
    use std::time::Duration;

    const OLD: &str = "rk_fixture_recovery_original";
    const NEW: &str = "rk_fixture_recovery_replacement";
    const LATER: &str = "rk_fixture_recovery_later";
    const NODE: &str = "sh_wk_fixture_recovery_node";
    const ID: &str = "rw_recovery_fixture";

    struct Cancelled(Arc<AtomicBool>);
    impl Drop for Cancelled {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    struct RecoveringAccount {
        inner: TestAccount,
        core: Mutex<Weak<Core>>,
        calls: AtomicUsize,
        entered: tokio::sync::Notify,
        cancelled: Arc<AtomicBool>,
        refuse: bool,
        replace_unverified: AtomicBool,
        // Actual callbacks/writers retain their fixture storage and server.
        _home: Arc<tempfile::TempDir>,
        _server: OwnedEngineSeen,
    }
    impl RecoveringAccount {
        async fn install(&self, expected: &Workspace, replacement: &Workspace) -> bool {
            let Some(core) = self.core.lock().unwrap().upgrade() else {
                return false;
            };
            let owned = core.clone();
            let expected = expected.clone();
            let replacement = replacement.clone();
            core.spawn_blocking_write(move || {
                let mut current = owned.workspace.lock().unwrap();
                if current.as_ref() != Some(&expected) {
                    return false;
                }
                let saved = owned
                    .store
                    .update_current(|store| {
                        let Some(cloud) = &mut store.cloud else {
                            return false;
                        };
                        if cloud.key != expected.key
                            || cloud.base_url != expected.base_url
                            || cloud.workspace_id != expected.workspace_id
                        {
                            return false;
                        }
                        cloud.key = replacement.key.clone();
                        true
                    })
                    .unwrap_or(false);
                if saved {
                    *current = Some(replacement);
                }
                saved
            })
            .await
            .unwrap_or(false)
        }
    }
    impl AccountPlugin for RecoveringAccount {
        fn attach(&self, core: &Arc<Core>) {
            *self.core.lock().unwrap() = Arc::downgrade(core);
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
            self.inner.maintain()
        }
        fn recover_workspace_key<'a>(
            &'a self,
            refused: &'a Workspace,
            workspace_id: &'a str,
        ) -> BoxFuture<'a, Option<(Workspace, client::WorkspaceInfo)>> {
            let attempt = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
            Box::pin(async move {
                assert_eq!(refused.key, Secret::new(OLD));
                assert_eq!(workspace_id, ID);
                self.entered.notify_one();
                if self.replace_unverified.swap(false, Ordering::AcqRel) {
                    // Actual account installation changes the current key
                    // without verifying it. The old GET then loses its CAS.
                    let core = self.core.lock().unwrap().upgrade();
                    let mut replacement = refused.clone();
                    replacement.key = Secret::new(NEW);
                    if self.install(refused, &replacement).await {
                        if let Some(core) = core {
                            core.publish_rediscovered_workspace(Some(&replacement));
                        }
                    }
                    return None;
                }
                if self.refuse {
                    return None;
                }
                if attempt == 1 {
                    let _cancelled = Cancelled(self.cancelled.clone());
                    return std::future::pending().await;
                }
                assert_eq!(
                    refused.source,
                    WorkspaceSource::Cloud,
                    "no pasted-key recovery authority"
                );
                let mut replacement = refused.clone();
                replacement.key = Secret::new(NEW);
                // A real successful workspace GET, not an invented info tuple.
                let info = client::workspace_info(&replacement).await.ok()?;
                if info.id != workspace_id || !self.install(refused, &replacement).await {
                    return None;
                }
                Some((replacement, info))
            })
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

    struct Fixture {
        core: Arc<Core>,
        account: Arc<RecoveringAccount>,
        seen: OwnedEngineSeen,
        workspace: Workspace,
    }
    fn fixture(pasted: bool, node: bool, refuse: bool) -> Fixture {
        fixture_with_refusal_observer(pasted, node, refuse, Box::new(|| {}))
    }
    fn fixture_with_refusal_observer(
        pasted: bool,
        node: bool,
        refuse: bool,
        on_refusal: Box<dyn Fn() + Send>,
    ) -> Fixture {
        let home = Arc::new(tempfile::tempdir().unwrap());
        let (url, seen) = fake_engine(Box::new(move |request| {
            assert_eq!(request.method, "GET");
            assert!(request.path == "/v1/workspace" || request.path == "/relay-node/v1/workspace");
            let authorization = request.header("authorization").unwrap_or_default();
            if authorization == format!("Bearer {NEW}")
                || authorization == format!("Bearer {LATER}")
            {
                Some((
                    200,
                    serde_json::json!({"ok": true, "data": {"id": ID, "name": "Recovered"}})
                        .to_string(),
                ))
            } else {
                assert!(
                    authorization == format!("Bearer {OLD}")
                        || authorization == format!("Bearer {NODE}")
                );
                on_refusal();
                Some((401, serde_json::json!({"ok": false, "error": {"code": "unauthorized", "message": "fixture refusal"}}).to_string()))
            }
        }));
        let account = Arc::new(RecoveringAccount {
            inner: TestAccount::new(),
            core: Mutex::default(),
            calls: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            cancelled: Arc::new(AtomicBool::new(false)),
            refuse,
            replace_unverified: AtomicBool::new(false),
            _home: home.clone(),
            _server: seen.clone(),
        });
        let mut env = std::collections::BTreeMap::new();
        if pasted {
            env.insert("RELAY_API_KEY".into(), OLD.into());
            env.insert("RELAY_BASE_URL".into(), url.clone());
        } else if node {
            let relay_home = home.path().join("relay-home");
            std::fs::create_dir_all(&relay_home).unwrap();
            std::fs::write(
                relay_home.join("workspaces.json"),
                serde_json::json!({"active": "fixture", "workspaces": {
                    "fixture": {"key": NODE, "base_url": url, "control_url": url}
                }})
                .to_string(),
            )
            .unwrap();
            env.insert(
                "AGENT_RELAY_HOME".into(),
                relay_home.to_string_lossy().into_owned(),
            );
        }
        let config = Config {
            paths: CorePaths::for_socket(home.path().join("core.sock")).unwrap(),
            home: home.path().into(),
            app_data_dir: home.path().join("app-data"),
            env,
            version: "test".into(),
            host_name: "Recovery Fixture".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        };
        let (core, _signals) = Core::with_plugins(
            config,
            Plugins {
                account: Some(account.clone()),
                ..Default::default()
            },
        );
        if !pasted && !node {
            core.store
                .update_current(|store| {
                    store.cloud = Some(crate::relay::store::CloudWorkspace {
                        key: Secret::new(OLD),
                        base_url: url,
                        workspace_id: Some(ID.into()),
                        ..Default::default()
                    })
                })
                .unwrap();
        }
        let workspace = core
            .discover()
            .expect("fixture's actual discovery selects its own credential");
        *core.workspace.lock().unwrap() = Some(workspace.clone());
        core.publish_rediscovered_workspace(Some(&workspace));
        // A previously known workspace ID allows recovery after this refusal.
        core.hub
            .update(|status| status.workspace.workspace_id = Some(ID.into()));
        Fixture {
            core,
            account,
            seen,
            workspace,
        }
    }
    fn gets(f: &Fixture, key: &str) -> usize {
        let authorization = format!("Bearer {key}");
        f.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.header("authorization") == Some(authorization.as_str()))
            .count()
    }
    async fn expired_first(
        f: &Fixture,
        replace_current: bool,
    ) -> Result<WorkspaceStatus, RpcError> {
        let owned = f.core.clone();
        let mut task = f
            .core
            .spawn_owned_write(async move { owned.verify_workspace().await });
        let entered = within(Duration::from_secs(2), f.account.entered.notified())
            .await
            .is_ok();
        let owned_before = {
            let waiting = f.core.blocking_writes_stopped();
            tokio::pin!(waiting);
            futures_util::poll!(&mut waiting).is_pending()
        };
        let pending_before = !f.account.cancelled.load(Ordering::Acquire);
        let mut replacement_verified = !replace_current;
        if entered && replace_current {
            let mut replacement = f.workspace.clone();
            replacement.key = Secret::new(NEW);
            if let Ok(Ok(info)) =
                within(Duration::from_secs(2), client::workspace_info(&replacement)).await
            {
                if within(
                    Duration::from_secs(2),
                    f.account.install(&f.workspace, &replacement),
                )
                .await
                    == Ok(true)
                {
                    f.core.hub.update(|status| {
                        status.workspace.verification = Verification::Verified;
                        status.workspace.workspace_id = Some(info.id);
                        status.workspace.workspace_name = Some(info.name);
                        status.workspace.checked_at_ms = Some(now_ms());
                    });
                    replacement_verified = true;
                }
            }
        }
        if entered {
            // Real HTTP and the actual recovery entry have completed first.
            // Only then control the unchanged production 30-second timer.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(30)).await;
            tokio::time::resume();
        } else {
            f.core.request_shutdown();
        }
        let (on_time, result) = joined_within(Duration::from_secs(2), &mut task).await;
        let cleanup_settled = if result.is_err() {
            task.abort();
            let (_, settled) = joined_within(Duration::from_secs(2), &mut task).await;
            settled.is_ok()
        } else {
            true
        };
        let drained = within(Duration::from_secs(2), f.core.blocking_writes_stopped()).await;
        assert!(on_time, "actual caller observed within the wall deadline");
        assert!(
            cleanup_settled,
            "any still-pending caller joined before cleanup"
        );
        assert!(
            replacement_verified,
            "competing credential verified and saved before expiry"
        );
        assert!(
            entered && owned_before && pending_before,
            "actual recovery/owned permit were pending before deadline"
        );
        assert!(
            f.account.cancelled.load(Ordering::Acquire),
            "actual pending callback dropped"
        );
        assert!(
            matches!(drained, Ok(true)),
            "real owned writer settled before fixture cleanup"
        );
        result
            .expect("deadline completed the caller")
            .expect("caller did not panic")
    }
    async fn finish(f: &Fixture) {
        f.core.request_shutdown();
        f.core.stop().await;
        assert!(matches!(
            within(Duration::from_secs(2), f.core.blocking_writes_stopped()).await,
            Ok(true)
        ));
    }

    #[tokio::test]
    async fn n47_workspace_recovery_uses_captured_identity_and_refuses_changed_or_unknown_subjects()
    {
        let Some(containment)=crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
            concat!(module_path!(), "::", "n47_workspace_recovery_uses_captured_identity_and_refuses_changed_or_unknown_subjects"),
            Duration::from_secs(60),
        ) else {return;};
        crate::relay::op_sender::fifo_test_child::loading(&containment);
        // The owned child retains a bounded redacted output tail. Emit only
        // static phase/checkpoint names during unwind, after the original
        // panic backtrace, so that tail can identify the failing control.
        struct PhaseDiagnostic {
            phase: &'static str,
            checkpoint: &'static str,
        }
        impl Drop for PhaseDiagnostic {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    use std::io::Write as _;
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "recovery fixture failed: phase={} checkpoint={}",
                        self.phase,
                        self.checkpoint
                    );
                }
            }
        }
        // CLI credentials are deliberately ignored without relay-cli. Keep
        // the real pasted-key control only where that source exists, and
        // exercise legacy Cloud status-only identity in both feature modes.
        let phases = if cfg!(feature = "relay-cli") {
            vec![
                "same",
                "status-only",
                "cloud-status-only",
                "unknown",
                "replaced",
                "status-mismatch",
            ]
        } else {
            vec![
                "same",
                "cloud-status-only",
                "unknown",
                "replaced",
                "status-mismatch",
            ]
        };
        for phase in phases {
            let mut diagnostic = PhaseDiagnostic {
                phase,
                checkpoint: "fixture-setup",
            };
            let current = Arc::new(Mutex::new(Weak::<Core>::new()));
            let reading = current.clone();
            let changed = Arc::new(AtomicBool::new(false));
            let did_change = changed.clone();
            let f = fixture_with_refusal_observer(
                phase == "status-only",
                false,
                true,
                Box::new(move || {
                    let Some(core) = reading.lock().unwrap().upgrade() else {
                        return;
                    };
                    if phase == "replaced" {
                        let saved = core
                            .store
                            .update_current(|s| {
                                let cloud = s.cloud.as_mut().unwrap();
                                cloud.key = Secret::new(LATER);
                                cloud.workspace_id = Some("rw_other_recovery_subject".into());
                            })
                            .is_ok();
                        did_change.store(saved && core.rediscover_workspace(), Ordering::Release);
                    } else if phase == "status-mismatch" {
                        core.hub.update(|status| {
                            status.workspace.workspace_id = Some("rw_other_recovery_subject".into())
                        });
                        did_change.store(true, Ordering::Release);
                    }
                }),
            );
            *current.lock().unwrap() = Arc::downgrade(&f.core);
            diagnostic.checkpoint = "prepare-subject-identity";
            if phase == "cloud-status-only" {
                f.core
                    .store
                    .update_current(|s| s.cloud.as_mut().unwrap().workspace_id = None)
                    .unwrap();
                f.core.rediscover_workspace();
                f.core
                    .hub
                    .update(|status| status.workspace.workspace_id = Some(ID.into()));
            }
            if phase == "unknown" {
                f.core
                    .store
                    .update_current(|s| s.cloud.as_mut().unwrap().workspace_id = None)
                    .unwrap();
                f.core.rediscover_workspace();
                f.core
                    .hub
                    .update(|status| status.workspace.workspace_id = None);
            }
            diagnostic.checkpoint = "capture-and-await-recovery-owner";
            let expected = f.core.workspace();
            let source_ready = expected.as_ref().is_some_and(|workspace| {
                if phase == "status-only" {
                    cfg!(feature = "relay-cli")
                        && matches!(&workspace.source, WorkspaceSource::CliEnv(name) if name == "RELAY_API_KEY")
                } else {
                    workspace.source == WorkspaceSource::Cloud
                }
            });
            let status_only_ready = !matches!(phase, "status-only" | "cloud-status-only")
                || (expected
                    .as_ref()
                    .is_some_and(|workspace| workspace.workspace_id.is_none())
                    && f.core.status().workspace.workspace_id.as_deref() == Some(ID));
            let core = f.core.clone();
            let mut task = f
                .core
                .spawn_owned_write(async move { core.verify_workspace_with_identity().await });
            let (on_time, result) = joined_within(Duration::from_secs(5), &mut task).await;
            let normal = on_time && matches!(&result, Ok(Ok(_)));
            let observed = match result {
                Ok(Ok(value)) => Some(value),
                Ok(Err(error)) => {
                    if error.is_panic() {
                        crate::relay::server::discard_panic_payload(error.into_panic());
                    }
                    None
                }
                Err(_) => {
                    task.abort();
                    if let Err(error) = task.await {
                        if error.is_panic() {
                            crate::relay::server::discard_panic_payload(error.into_panic());
                        }
                    }
                    None
                }
            };
            diagnostic.checkpoint = "snapshot-before-cleanup";
            let calls = f.account.calls.load(Ordering::Acquire);
            let actual = f.core.workspace();
            let status = f.core.status().workspace;
            let old_gets = gets(&f, OLD);
            let later_gets = gets(&f, LATER);
            diagnostic.checkpoint = "owned-cleanup";
            finish(&f).await;
            drop(f); // Joins the actual HTTP fixture before changed assertions.
            diagnostic.checkpoint = "assert-recovery-owner-settled";
            assert!(normal, "actual refused GET/recovery owner settled: {phase}");
            assert!(
                source_ready && status_only_ready,
                "actual discovered source and status-only identity preconditions: {phase}"
            );
            diagnostic.checkpoint = "assert-original-get-count";
            assert_eq!(old_gets, 1);
            diagnostic.checkpoint = "assert-no-replacement-get";
            assert_eq!(
                later_gets, 0,
                "no replacement credential lookup borrowed by refused A"
            );
            diagnostic.checkpoint = "assert-captured-compatible-id-calls";
            assert_eq!(
                calls,
                usize::from(matches!(
                    phase,
                    "same" | "status-only" | "cloud-status-only"
                )),
                "constructor receives only A's captured compatible ID"
            );
            if phase == "replaced" {
                diagnostic.checkpoint = "assert-replacement-callback";
                assert!(changed.load(Ordering::Acquire));
                diagnostic.checkpoint = "assert-replacement-current-identity";
                assert!(actual.as_ref().is_some_and(|w| w.key == Secret::new(LATER)
                    && w.workspace_id.as_deref() == Some("rw_other_recovery_subject")));
                diagnostic.checkpoint = "assert-replacement-refusal-result";
                assert!(matches!(observed, Some(Ok((_, None)))));
                diagnostic.checkpoint = "assert-replacement-status-pending";
                assert_eq!(status.verification, Verification::Pending);
            } else {
                diagnostic.checkpoint = "assert-current-workspace-unchanged";
                assert_eq!(
                    actual, expected,
                    "refusal cannot install or relabel a workspace"
                );
                diagnostic.checkpoint = "assert-unauthorized-refusal";
                assert!(
                    matches!(observed,Some(Err(ref error)) if error.data.kind==ErrorKind::Unauthorized)
                );
                if phase == "status-mismatch" {
                    diagnostic.checkpoint = "assert-status-mismatch-callback";
                    assert!(changed.load(Ordering::Acquire));
                    diagnostic.checkpoint = "assert-status-mismatch-identity";
                    assert_eq!(
                        status.workspace_id.as_deref(),
                        Some("rw_other_recovery_subject")
                    );
                }
            }
        }
        crate::relay::op_sender::fifo_test_child::complete(&containment);
    }

    #[tokio::test]
    async fn a_timed_out_account_recovery_is_retried_by_unchanged_refresh_and_then_verified() {
        let f = fixture(false, false, false);
        let error = expired_first(&f, false).await.unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::RelaycastUnreachable);
        assert!(error.data.retryable);
        assert_eq!(
            f.core.status().workspace.verification,
            Verification::Unreachable
        );
        assert_eq!(f.core.workspace(), Some(f.workspace.clone()));
        assert_eq!(f.account.calls.load(Ordering::Acquire), 1);
        assert_eq!(gets(&f, OLD), 1);
        let retried = within(Duration::from_secs(3), f.core.refresh_workspace()).await;
        let drained = within(Duration::from_secs(2), f.core.blocking_writes_stopped()).await;
        assert!(
            matches!(drained, Ok(true)),
            "replacement's actual saved write finished"
        );
        assert_eq!(retried.unwrap().verification, Verification::Verified);
        assert_eq!(f.core.workspace().unwrap().key, Secret::new(NEW));
        assert_eq!(f.account.calls.load(Ordering::Acquire), 2);
        assert_eq!(gets(&f, OLD), 2);
        assert_eq!(gets(&f, NEW), 1);
        assert_eq!(
            f.core.refresh_workspace().await.verification,
            Verification::Verified
        );
        assert_eq!(
            f.account.calls.load(Ordering::Acquire),
            2,
            "fresh verified state does not loop"
        );
        finish(&f).await;
    }
    #[tokio::test]
    async fn n38_unverified_replacement_cannot_settle_an_owed_workspace_key_migration() {
        let f = fixture(false, false, false);
        let owed = crate::relay::store::PendingKeyMigration {
            base_url: f.workspace.base_url.clone(),
            old_key: Secret::new("rk_displaced_migration_fixture"),
            workspace_id: ID.into(),
        };
        f.core
            .store
            .update_current(|store| {
                store.record_pending_key_migration(owed.clone());
            })
            .unwrap();
        f.core.hub.update(|status| {
            status.workspace.verification = Verification::Verified;
            status.workspace.checked_at_ms = Some(0); // actual stale refresh
        });
        f.account.replace_unverified.store(true, Ordering::Release);
        let first = within(Duration::from_secs(3), f.core.refresh_workspace()).await;
        let pending =
            crate::relay::store::StoreHandle::open(f.core.store.path(), &f.core.machine_prefix)
                .snapshot()
                .pending_key_migrations;
        let unverified_key = f.core.workspace().map(|workspace| workspace.key);
        let new_gets_before_verification = gets(&f, NEW);
        // The same actual refresh path may settle the owed entry only after
        // the replacement's own real workspace GET succeeds.
        let second = within(Duration::from_secs(3), f.core.refresh_workspace()).await;
        let settled =
            crate::relay::store::StoreHandle::open(f.core.store.path(), &f.core.machine_prefix)
                .snapshot()
                .pending_key_migrations;
        let new_gets_after_verification = gets(&f, NEW);
        finish(&f).await;
        let first = first.expect("old verification/current replacement race completed");
        assert_eq!(first.verification, Verification::Pending);
        assert_eq!(
            first.workspace_id.as_deref(),
            Some(ID),
            "a discovered ID exists but is not verification of the new key"
        );
        assert_eq!(unverified_key, Some(Secret::new(NEW)));
        assert_eq!(new_gets_before_verification, 0);
        assert_eq!(
            pending,
            Some(vec![owed]),
            "unverified Ok must preserve exact owed migration"
        );
        assert_eq!(second.unwrap().verification, Verification::Verified);
        assert_eq!(
            new_gets_after_verification, 1,
            "positive requires the new key's actual GET"
        );
        assert!(
            settled.as_ref().is_none_or(Vec::is_empty),
            "verified refresh settles the owed entry"
        );
    }

    #[tokio::test]
    async fn n41_migration_keeps_the_exact_verified_http_identity_and_owed_copies() {
        let f = fixture(false, false, false);
        let owed = crate::relay::store::PendingKeyMigration {
            base_url: f.workspace.base_url.clone(),
            old_key: Secret::new(OLD),
            workspace_id: ID.into(),
        };
        let foreign = crate::relay::store::PendingKeyMigration {
            base_url: "https://other.invalid".into(),
            ..owed.clone()
        };
        let observed: Result<_, &'static str> = async {
            let registration = |name: &str, base: &str| {
                serde_json::from_value::<crate::relay::store::Registration>(serde_json::json!({
                    "name": name, "agentID": format!("agent-{name}"),
                    "target": crate::relay::store::Target::new(
                        crate::relay::store::SessionKind::Codex, format!("session-{name}")),
                    "baseURL": base, "registeredAt": "2026-12-04T00:00:00Z",
                    "workspaceKey": OLD
                }))
                .map_err(|_| "valid saved registration fixture")
            };
            let primary = registration("migration-primary", &owed.base_url)?;
            let other = registration("migration-foreign", &foreign.base_url)?;
            f.core
                .store
                .update_current(|store| {
                    store.registrations.extend([primary, other]);
                    store.record_pending_key_migration(owed.clone());
                    store.record_pending_key_migration(foreign.clone());
                })
                .map_err(|_| "seed exact saved copies and debts")?;
            let saved = || {
                crate::relay::store::StoreHandle::open(f.core.store.path(), &f.core.machine_prefix)
                    .snapshot()
            };
            let untouched = || {
                let store = saved();
                store
                    .pending_key_migrations
                    .as_ref()
                    .is_some_and(|entries| {
                        entries.len() == 2 && entries.contains(&owed) && entries.contains(&foreign)
                    })
                    && store
                        .registrations
                        .iter()
                        .all(|r| r.workspace_key == Some(Secret::new(OLD)))
            };
            // The actual old-key GET is refused; account installation changes
            // the live key but returns no verified replacement. Its losing
            // publication must not attach identity to the current snapshot.
            f.account.replace_unverified.store(true, Ordering::Release);
            let (lost, lost_identity) = within(
                Duration::from_secs(3),
                f.core.verify_workspace_with_identity(),
            )
            .await
            .map_err(|_| "losing verification deadline")?
            .map_err(|_| "losing verification returned current snapshot")?;
            let stale_has_no_identity = lost.verification == Verification::Pending
                && lost_identity.is_none()
                && gets(&f, NEW) == 0
                && untouched();
            let (verified, proof) = within(
                Duration::from_secs(3),
                f.core.verify_workspace_with_identity(),
            )
            .await
            .map_err(|_| "replacement verification deadline")?
            .map_err(|_| "replacement real HTTP GET")?;
            let proof = proof.ok_or("own verified publication carries its identity")?;
            let actual_new_verified = verified.verification == Verification::Verified
                && proof.key == Secret::new(NEW)
                && gets(&f, NEW) == 1;
            // Matching key with a now-Pending status is still insufficient.
            let _ = f.core.update_current_workspace(Some(&proof), |status| {
                status.workspace.verification = Verification::Pending;
            });
            f.core.resolve_pending_key_migration(&proof, Some(ID));
            let pending_preserved = untouched();
            let (_, current_proof) = within(
                Duration::from_secs(3),
                f.core.verify_workspace_with_identity(),
            )
            .await
            .map_err(|_| "same-key verification deadline")?
            .map_err(|_| "same-key real HTTP GET")?;
            let current_proof = current_proof.ok_or("same-key verified publication")?;
            f.core
                .resolve_pending_key_migration(&current_proof, Some("rw_other"));
            let wrong_id_preserved = untouched();
            // A real saved-key change goes through production discovery;
            // it resets status while holding the same publication mutex.
            f.core
                .store
                .update_current(|store| {
                    if let Some(cloud) = &mut store.cloud {
                        cloud.key = Secret::new(LATER);
                    }
                })
                .map_err(|_| "save later discovered credential")?;
            let changed = f.core.rediscover_workspace();
            let later_unverified = changed
                && f.core.status().workspace.verification == Verification::Pending
                && gets(&f, LATER) == 0;
            f.core.resolve_pending_key_migration(&proof, Some(ID));
            let replacement_preserved = untouched();
            let (later, later_proof) = within(
                Duration::from_secs(3),
                f.core.verify_workspace_with_identity(),
            )
            .await
            .map_err(|_| "later verification deadline")?
            .map_err(|_| "later real HTTP GET")?;
            let later_proof = later_proof.ok_or("later own verified publication")?;
            // Even a new independently verified key is not the old caller's
            // identity. This distinguishes the exact-key fence from ID/status.
            f.core.resolve_pending_key_migration(&proof, Some(ID));
            let verified_replacement_preserved = untouched();
            f.core
                .resolve_pending_key_migration(&later_proof, later.workspace_id.as_deref());
            let settled = saved();
            let primary_key = settled
                .registrations
                .iter()
                .find(|r| r.name == "migration-primary")
                .and_then(|r| r.workspace_key.clone());
            let foreign_key = settled
                .registrations
                .iter()
                .find(|r| r.name == "migration-foreign")
                .and_then(|r| r.workspace_key.clone());
            Ok((
                stale_has_no_identity,
                actual_new_verified,
                pending_preserved,
                wrong_id_preserved,
                later_unverified,
                replacement_preserved,
                verified_replacement_preserved,
                later.verification,
                settled.pending_key_migrations,
                primary_key,
                foreign_key,
                gets(&f, OLD),
                gets(&f, NEW),
                gets(&f, LATER),
            ))
        }
        .await;
        finish(&f).await;
        let (
            stale,
            verified,
            pending,
            wrong_id,
            unverified,
            replaced,
            newer_verified,
            final_verification,
            debts,
            primary_key,
            foreign_key,
            old_gets,
            new_gets,
            later_gets,
        ) = observed.expect("actual migration observations settle before assertions");
        assert!(
            stale && verified,
            "actual losing publication has no proof; new key verifies by GET"
        );
        assert!(
            pending && wrong_id && unverified && replaced && newer_verified,
            "every unverified, replaced or mismatched identity preserves exact saved debt/copies"
        );
        assert_eq!(final_verification, Verification::Verified);
        assert_eq!(
            debts,
            Some(vec![foreign]),
            "only the verified current origin settles"
        );
        assert_eq!(primary_key, Some(Secret::new(LATER)));
        assert_eq!(foreign_key, Some(Secret::new(OLD)));
        assert_eq!(
            (old_gets, new_gets, later_gets),
            (1, 2, 1),
            "exact real HTTP verification witnesses"
        );
    }

    #[tokio::test]
    async fn n41_discovery_retains_the_key_mutex_through_actual_status_publication() {
        let Some(containment) =
            crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
                concat!(
                    module_path!(),
                    "::",
                    "n41_discovery_retains_the_key_mutex_through_actual_status_publication"
                ),
                Duration::from_secs(20),
            )
        else {
            return;
        };
        crate::relay::op_sender::fifo_test_child::loading(&containment);
        let f = fixture(false, false, true);
        let saved = f.core.store.update_current(|store| {
            if let Some(cloud) = &mut store.cloud {
                cloud.key = Secret::new(NEW);
            }
        });
        let (_publication_guard, publication) =
            discovery_publication_probe::once(&f.core.store.path());
        let (status_held, actual_publication_entered, key_fenced, holder_joined, discovery_joined) =
            std::thread::scope(|scope| {
                let (entered_tx, entered_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let owner = f.core.clone();
                let holder = scope.spawn(move || {
                    owner.hub.update(|_| {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                    });
                    true
                });
                let status_held = entered_rx.recv_timeout(Duration::from_secs(2)).is_ok();
                let discovering = f.core.clone();
                let discovery = scope.spawn(move || discovering.rediscover_workspace());
                // The actual function has installed the new key and reached
                // its real Hub publication while the Hub owner remains held.
                let actual_publication_entered =
                    publication.recv_timeout(Duration::from_secs(2)).is_ok();
                let key_fenced = actual_publication_entered
                    && matches!(
                        f.core.workspace.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    );
                // Always release and join both OS workers before any assertion.
                let _ = release_tx.send(());
                let settled = |result: std::thread::Result<bool>| match result {
                    Ok(done) => done,
                    Err(payload) => {
                        crate::relay::server::discard_panic_payload(payload);
                        false
                    }
                };
                (
                    status_held,
                    actual_publication_entered,
                    key_fenced,
                    settled(holder.join()),
                    settled(discovery.join()),
                )
            });
        let current = f.core.workspace();
        let status = f.core.status().workspace;
        finish(&f).await;
        assert!(
            saved.is_ok()
                && status_held
                && actual_publication_entered
                && holder_joined
                && discovery_joined
        );
        assert!(
            key_fenced,
            "real discovery keeps its key mutex while actual Hub publication is blocked"
        );
        assert_eq!(current.map(|w| w.key), Some(Secret::new(NEW)));
        assert_eq!(status.verification, Verification::Pending);
        assert_eq!(gets(&f, NEW), 0, "discovery is not verification");
        crate::relay::op_sender::fifo_test_child::complete(&containment);
    }

    #[tokio::test]
    async fn a_completed_account_refusal_stays_rejected_without_generic_refresh_retry() {
        let f = fixture(false, false, true);
        let first = f.core.verify_workspace().await.unwrap_err();
        assert_eq!(first.data.kind, ErrorKind::Unauthorized);
        assert_eq!(
            f.core.status().workspace.verification,
            Verification::Rejected
        );
        assert_eq!(
            f.core.refresh_workspace().await.verification,
            Verification::Rejected
        );
        assert_eq!(f.account.calls.load(Ordering::Acquire), 1);
        assert_eq!(gets(&f, OLD), 1);
        finish(&f).await;
    }
    #[tokio::test]
    async fn a_stopped_core_does_not_construct_account_recovery_after_a_real_refusal() {
        let f = fixture(false, false, false);
        f.core.request_shutdown();
        let result = within(Duration::from_secs(2), f.core.verify_workspace()).await;
        let calls = f.account.calls.load(Ordering::Acquire);
        let old_gets = gets(&f, OLD);
        finish(&f).await;
        assert!(matches!(result, Ok(Err(ref error))
            if error.data.kind == ErrorKind::RelaycastUnreachable));
        assert_eq!(
            old_gets, 1,
            "the actual workspace refusal reached recovery admission"
        );
        assert_eq!(calls, 0, "the AccountPlugin constructor itself never ran");
    }

    #[tokio::test]
    async fn workspace_publication_retains_the_credential_fence_through_hub_update() {
        let f = fixture(false, false, true);
        let mut replacement = f.workspace.clone();
        replacement.key = Secret::new(NEW);
        let replacement_for_writer = replacement.clone();
        let owned = f.core.clone();
        let (start, started) = std::sync::mpsc::channel();
        let (checked, observed) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            if started.recv_timeout(Duration::from_secs(2)).is_err() {
                return false;
            }
            let excluded = matches!(
                owned.workspace.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            let _ = checked.send(excluded);
            let mut current = owned.workspace.lock().unwrap();
            *current = Some(replacement_for_writer);
            owned.hub.update(|status| {
                status.workspace.verification = Verification::Verified;
                status.workspace.workspace_name = Some("Replacement".into());
            });
            true
        });
        let mut excluded = false;
        let published = f
            .core
            .update_current_workspace(Some(&f.workspace), |status| {
                // This is the actual publication callback, after the credential
                // comparison and before the status write. The competing writer
                // must still be excluded at this precise boundary.
                let _ = start.send(());
                excluded = observed
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap_or(false);
                status.workspace.verification = Verification::Unreachable;
            });
        let writer_finished = writer.join().unwrap_or(false);
        let status_after = f.core.status().workspace;
        let current_after = f.core.workspace();
        let stale = f
            .core
            .update_current_workspace(Some(&f.workspace), |status| {
                status.workspace.verification = Verification::Rejected;
            });
        // A delayed discovery publication is fenced by the same key check.
        f.core.publish_rediscovered_workspace(Some(&f.workspace));
        let final_status = f.core.status().workspace;
        finish(&f).await;
        assert!(published.is_some() && excluded && writer_finished);
        assert_eq!(current_after, Some(replacement));
        assert_eq!(status_after.verification, Verification::Verified);
        assert_eq!(status_after.workspace_name.as_deref(), Some("Replacement"));
        assert!(stale.is_none());
        assert_eq!(final_status, status_after);
    }
    #[cfg(feature = "relay-cli")]
    #[tokio::test]
    async fn interrupted_pasted_recovery_and_refused_node_credentials_do_not_gain_generic_retries()
    {
        let pasted = fixture(true, false, false);
        let error = expired_first(&pasted, false).await.unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::Unauthorized);
        assert_eq!(
            pasted.core.status().workspace.verification,
            Verification::Rejected
        );
        assert_eq!(
            pasted.core.refresh_workspace().await.verification,
            Verification::Rejected
        );
        assert_eq!(pasted.account.calls.load(Ordering::Acquire), 1);
        assert_eq!(gets(&pasted, OLD), 1);
        finish(&pasted).await;
        let node = fixture(false, true, false);
        let error = node.core.verify_workspace().await.unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::Unauthorized);
        assert_eq!(
            node.core.status().workspace.verification,
            Verification::Rejected
        );
        assert_eq!(
            node.core.refresh_workspace().await.verification,
            Verification::Rejected
        );
        assert_eq!(
            node.account.calls.load(Ordering::Acquire),
            0,
            "node recovery never constructed"
        );
        let seen = node.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/relay-node/v1/workspace");
        drop(seen);
        finish(&node).await;
    }
    #[tokio::test]
    async fn an_old_interrupted_recovery_never_downgrades_the_current_verified_workspace() {
        let f = fixture(false, false, false);
        let status = expired_first(&f, true).await.unwrap();
        assert_eq!(status.verification, Verification::Verified);
        assert_eq!(f.core.workspace().unwrap().key, Secret::new(NEW));
        assert_eq!(f.account.calls.load(Ordering::Acquire), 1);
        assert_eq!(gets(&f, OLD), 1);
        assert_eq!(gets(&f, NEW), 1);
        assert_eq!(
            f.core.refresh_workspace().await.verification,
            Verification::Verified
        );
        assert_eq!(f.account.calls.load(Ordering::Acquire), 1);
        finish(&f).await;
    }
}
