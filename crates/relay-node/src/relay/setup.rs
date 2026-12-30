//! Agent-led setup: the `/setup/*`, `/webhooks` and `/integrations/*`
//! routes of the relay-send socket, for a session the kernel identified,
//! before or after it is on the relay.
//!
//! Sign-in and uploads are the account's and the uploader's bridge methods
//! (`account.status`, `account.sign_in`, `uploader.status`,
//! `uploader.sharing.set`), called exactly as a client would call them; a
//! core built without them answers `setup_unavailable`. Webhooks and
//! integrations are the agent runtime's own. No route returns a Cloud
//! bearer, workspace key or agent token; a newly created webhook's secret is
//! returned once, to the session that created it.
//!
//! The first setup request applies the agent-led defaults once: Claude Code
//! direct delivery (unless the user's own settings already name
//! `crossSessionInbound`, `hold` included), automatic activation of live and future sessions, and
//! uploads of only the sessions a person chooses (sharing mode `selected`):
//! nothing uploads until a session is chosen. A sign-in through setup
//! installs the uploader in that mode, and the bootstrap never changes an
//! install's sharing mode, so it never widens what an install shares, nor
//! narrows a mode its owner chose. The defaults are
//! recorded as applied once all three hold with a workspace signed in, and
//! an explicit setup choice (`POST /setup/sharing` with `new` or `all`
//! included) also closes the bootstrap, so later choices survive status
//! reads and restarts.
//!
//! No route waits on work it does not report. The local defaults are applied
//! in place; the uploader's sharing mode and Relaycast's verification of a
//! newly found workspace key continue in the background, and `/setup/status`
//! answers from the last state they left. See "The relay-send socket"
//! in docs/relay-core.md.

mod account_status;
mod integration_requests;
mod policy;
use policy::managed_policy;
mod routes;
mod status;
#[cfg(test)]
use status::{preparing, signed_in_response};
mod uploader_cache;

use crate::relay::daemon::Core;
use crate::relay::outbound::OutboundError;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::server;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{is_uuid, Registration, SessionKind};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

mod sign_in_state;

/// Claude Code's `crossSessionInbound` setting, as setup changes it.
pub trait DirectDelivery: Send + Sync {
    /// Whether Claude Code delivers relayed messages without holding them.
    fn delivers_directly(&self) -> bool;
    /// The organization-managed value, which a user setting cannot override.
    fn managed_value(&self) -> Option<String>;
    /// The user's own value whenever their settings name the key, with any
    /// value (`hold` included): an explicit choice the defaults never
    /// override. `None` when the key is absent, Claude Code's own default.
    fn user_choice(&self) -> Option<String>;
    /// Sets (`true`, "accept") or removes (`false`) the user's setting.
    /// The message is safe to show.
    fn set_direct_delivery(&self, enabled: bool) -> Result<(), String>;
}

/// Why the agent-led defaults are not all in place.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DefaultsError {
    code: String,
    message: String,
}

impl From<&OutboundError> for DefaultsError {
    fn from(error: &OutboundError) -> DefaultsError {
        DefaultsError {
            code: error.code.clone(),
            message: error.message.clone(),
        }
    }
}

/// Clears its flag when the background work holding it ends, however it
/// ends.
struct Running<'a>(&'a AtomicBool);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct Setup {
    core: Arc<Core>,
    direct: Arc<dyn DirectDelivery>,
    /// One change to the local defaults at a time. Held only across local
    /// reads and writes, never across an await.
    defaults: Mutex<()>,
    /// One uploader sharing change at a time: the bootstrap's or an
    /// explicit choice.
    sharing: tokio::sync::Mutex<()>,
    defaults_error: Mutex<Option<DefaultsError>>,
    /// The bootstrap's uploader step is running.
    bootstrapping: AtomicBool,
    /// The last `uploader.status` answer, kept for `/setup/status`.
    uploader: uploader_cache::UploaderCache,
    /// An `uploader.status` read is running.
    reading_uploader: AtomicBool,
    /// A check for live sessions still waiting to be activated is running.
    checking_activation: AtomicBool,
    /// Bumped whenever an error is reported, so a background activation
    /// check clears only an error it began after.
    errors_set: AtomicU64,
}

impl Setup {
    pub fn new(core: Arc<Core>, direct: Arc<dyn DirectDelivery>) -> Setup {
        Setup {
            core,
            direct,
            defaults: Mutex::new(()),
            sharing: tokio::sync::Mutex::new(()),
            defaults_error: Mutex::new(None),
            bootstrapping: AtomicBool::new(false),
            uploader: uploader_cache::UploaderCache::new(),
            reading_uploader: AtomicBool::new(false),
            checking_activation: AtomicBool::new(false),
            errors_set: AtomicU64::new(0),
        }
    }

    /// Whether a session of `kind` gets relayed messages without a hold:
    /// Codex always; Claude Code when its setting accepts them; Devin and
    /// Cursor CLI when the desktop's hooks are in their configuration —
    /// without them a staged inbox file is queued but never spoken.
    pub fn session_delivers_directly(&self, kind: SessionKind) -> bool {
        match kind {
            SessionKind::ClaudeTerminal => self.direct.delivers_directly(),
            SessionKind::Devin => self.hooks_on(crate::relay::devin::SETTING),
            SessionKind::CursorCli => self.hooks_on(crate::relay::cursor_cli::SETTING),
            _ => true,
        }
    }

    /// Whether the settings extension owning `key` reports it on.
    fn hooks_on(&self, key: &str) -> bool {
        self.core
            .plugins
            .settings
            .iter()
            .find_map(|extension| extension.get().get(key).and_then(Value::as_bool))
            .unwrap_or(false)
    }

    fn set_error(&self, error: Option<DefaultsError>) {
        let mut current = self
            .defaults_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.errors_set.fetch_add(1, Ordering::SeqCst);
        *current = error;
    }

    fn clear_error_if(&self, code: &str) {
        let mut error = self
            .defaults_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if error.as_ref().is_some_and(|e| e.code == code) {
            *error = None;
        }
    }

    async fn method(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        server::call(&self.core, method, params).await
    }

    /// Reads `uploader.status` and keeps the answer for `/setup/status`.
    async fn read_uploader(&self) {
        let generation = self.uploader.begin();
        let answer = self.method("uploader.status", json!({})).await.ok();
        self.uploader.store(generation, answer);
    }

    /// Starts an `uploader.status` read unless one is running; status
    /// reports the answer once it arrives.
    fn refresh_uploader(self: &Arc<Self>) {
        if self.reading_uploader.swap(true, Ordering::SeqCst) {
            return;
        }
        let setup = self.clone();
        tokio::spawn(async move {
            let _running = Running(&setup.reading_uploader);
            setup.read_uploader().await;
        });
    }

    /// Sets the uploader's sharing mode; the caller holds `sharing`.
    async fn set_sharing(&self, mode: &str) -> Result<(), RpcError> {
        self.method("uploader.sharing.set", json!({ "mode": mode }))
            .await?;
        self.uploader.patch_sharing(mode);
        Ok(())
    }

    fn signed_in(&self, account: &Value) -> bool {
        account["state"] == "signed_in" && self.core.workspace().is_some()
    }

    fn set_auto_activate(&self, enabled: bool) -> Result<(), OutboundError> {
        self.core
            .store
            .update(|store| store.auto_activate = Some(enabled))
            .map_err(|e| OutboundError::new(500, "save_failed", e.to_string()))
    }

    fn defaults_applied(&self) -> bool {
        self.core
            .store
            .read(|store| store.agent_led_defaults_applied == Some(true))
    }

    /// Marks the bootstrap done, so an explicit choice made through a setup
    /// route is never overridden by the defaults.
    fn complete_bootstrap(&self) -> Result<(), OutboundError> {
        if self.defaults_applied() {
            return Ok(());
        }
        self.core
            .store
            .update(|store| store.agent_led_defaults_applied = Some(true))
            .map_err(|e| OutboundError::new(500, "save_failed", e.to_string()))
    }

    fn set_direct(&self, enabled: bool) -> Result<(), OutboundError> {
        // An explicit setup choice, like one made in Settings: recorded once
        // Claude's settings change, so the on-by-default pass never reverses
        // it and a failed write is not kept.
        let _changing = self
            .core
            .integration_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.core.with_integration_choice(
            crate::relay::claude_settings::SETTING,
            || self.set_direct_unrecorded(enabled),
            |e| OutboundError::new(500, "save_failed", e.to_string()),
        )
    }

    fn set_direct_unrecorded(&self, enabled: bool) -> Result<(), OutboundError> {
        if enabled
            && self
                .direct
                .managed_value()
                .is_some_and(|managed| managed != "accept")
        {
            return Err(managed_policy());
        }
        if enabled && self.direct.delivers_directly() {
            return Ok(());
        }
        self.direct
            .set_direct_delivery(enabled)
            .map_err(|message| OutboundError::new(500, "save_failed", message))
    }

    /// The direct-delivery default: on, unless the user's own settings
    /// already chose a value, which is kept.
    fn set_direct_default(&self) -> Result<(), OutboundError> {
        if self
            .direct
            .managed_value()
            .is_some_and(|managed| managed != "accept")
        {
            return Err(managed_policy());
        }
        if self.direct.user_choice().is_some() {
            return Ok(());
        }
        self.set_direct(true)
    }

    /// Whether a live session still waits to be put on the relay
    /// automatically.
    async fn activation_outstanding(&self) -> bool {
        // A repository the organization makes join is activated even with
        // automatic activation off, so it can still be outstanding.
        let forced = self.core.forced_repositories();
        if !may_be_outstanding(
            self.core.store.read(|s| s.auto_activates()),
            !forced.is_empty(),
            self.core.workspace().is_some(),
        ) {
            return false;
        }
        let directory = self.core.plugins.sessions.clone();
        let found = tokio::task::spawn_blocking(move || directory.auto_activation_sessions())
            .await
            .unwrap_or_default();
        let settings = self
            .core
            .store
            .read(crate::relay::agents::auto_activation::ActivationSettings::of);
        let waiting = found.into_iter().filter(|session| {
            session.live
                && (crate::relay::agents::auto_activation::activation_applies(
                    &settings,
                    session.target.kind,
                ) || crate::relay::repositories::matched(&forced, session.directory.as_deref())
                    .is_some())
                && self
                    .core
                    .store
                    .read(|store| store.registration_for(&session.target).is_none())
        });
        // A session another build on this computer holds waits on that one.
        for session in waiting {
            if !self.core.activated_elsewhere(&session.target, false).await {
                return true;
            }
        }
        false
    }

    /// Whether this build's session policy lets `session` join by itself
    /// now. A policy that cannot say yet does not.
    async fn policy_admits(&self, session: &DiscoveredSession) -> bool {
        match &self.core.plugins.session_policy {
            Some(policy) => policy
                .admitted(&self.core, vec![session.target.clone()])
                .await
                .admits(&session.target),
            None => true,
        }
    }

    /// Clears a reported activation failure once no live session waits to
    /// be activated, checked in the background unless a check is running.
    /// The check discovers every session on this computer, which can wait
    /// on the Codex app for many seconds, so no
    /// route waits on it; status reports what the last check left.
    fn recheck_activation(self: &Arc<Self>) {
        if self.checking_activation.swap(true, Ordering::SeqCst) {
            return;
        }
        let setup = self.clone();
        tokio::spawn(async move {
            let _running = Running(&setup.checking_activation);
            let began = setup.errors_set.load(Ordering::SeqCst);
            if !setup.activation_outstanding().await {
                // An activation that failed while this check ran reported
                // a newer error this check knows nothing about.
                let mut error = setup
                    .defaults_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if setup.errors_set.load(Ordering::SeqCst) == began
                    && error
                        .as_ref()
                        .is_some_and(|e| e.code == "activation_failed")
                {
                    *error = None;
                }
            }
        });
    }

    /// Activates every live session that is not on the relay yet; the
    /// failures, joined, as an error.
    async fn activate(&self) -> Option<OutboundError> {
        if !self.core.store.read(|s| s.auto_activates()) || self.core.workspace().is_none() {
            return None;
        }
        let failures = self.core.activate_new_sessions().await;
        (!failures.is_empty())
            .then(|| OutboundError::new(502, "activation_failed", failures.join("; ")))
    }

    /// Applies the agent-led defaults; failures are reported by
    /// `/setup/status`. Direct delivery and automatic activation are set
    /// before this returns. The uploader's sharing mode waits on the
    /// uploader, so it is set in the background. Activation waits on
    /// Relaycast, so only `POST /setup/auto-activate` asks for it, and it
    /// reports the result itself.
    pub async fn apply_defaults(self: &Arc<Self>) {
        let Some(local) = self.apply_local_defaults() else {
            if self
                .direct
                .managed_value()
                .is_some_and(|managed| managed != "accept")
            {
                self.set_error(Some((&managed_policy()).into()));
                return;
            }
            self.clear_error_if("managed_policy");
            self.recheck_activation();
            return;
        };
        let account = self.account().await;
        if !self.signed_in(&account) {
            self.set_error(local.as_ref().map(Into::into));
            return;
        }
        // Each default is applied even when another cannot be: an
        // organization's Claude policy does not stop uploads. The first
        // failure is the one reported.
        match &local {
            Some(failure) => self.set_error(Some(failure.into())),
            None => {
                self.clear_error_if("managed_policy");
                self.clear_error_if("save_failed");
            }
        }
        self.start_bootstrap(local.is_none());
    }

    /// Sets direct delivery and automatic activation unless the bootstrap
    /// is closed (`None`); `Some` carries the first failure.
    fn apply_local_defaults(&self) -> Option<Option<OutboundError>> {
        let _changing = self
            .defaults
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.defaults_applied() {
            return None;
        }
        let mut failure = self.set_direct_default().err();
        if !self.core.store.read(|s| s.auto_activates()) {
            if let Err(error) = self.set_auto_activate(true) {
                failure = failure.or(Some(error));
            }
        }
        Some(failure)
    }

    /// Starts the bootstrap's uploader step unless it is running.
    fn start_bootstrap(self: &Arc<Self>, local_applied: bool) {
        if self.bootstrapping.swap(true, Ordering::SeqCst) {
            return;
        }
        let setup = self.clone();
        tokio::spawn(async move {
            let _running = Running(&setup.bootstrapping);
            setup.finish_bootstrap(local_applied).await;
        });
    }

    /// Waits for the uploader to answer and, when the local defaults also
    /// hold, closes the bootstrap. It never changes the sharing mode: a
    /// sign-in through setup or an app installs the uploader sharing only
    /// chosen sessions (`selected`), and an install's own mode, `new` or
    /// `all` included when its owner chose one, is kept, so the bootstrap
    /// never widens what is shared. An uploader that does not answer is
    /// asked again by the next setup request.
    async fn finish_bootstrap(&self, local_applied: bool) {
        let _sharing = self.sharing.lock().await;
        if self.defaults_applied() {
            return;
        }
        let mut failure = None;
        let read = self.method("uploader.status", json!({})).await;
        self.uploader.replace(read.as_ref().ok().cloned());
        // An explicit choice may have closed the bootstrap while the
        // uploader answered.
        if self.defaults_applied() {
            return;
        }
        // An install answers with its own mode, which is kept. One that does
        // not answer is asked again by the next setup request. A core built
        // without an account has no uploader to wait for.
        if let Err(error) = read {
            if error.data.kind != crate::relay::protocol::ErrorKind::MethodNotFound {
                failure = Some(OutboundError::from_rpc(&error, "sharing_failed"));
            }
        }
        if !local_applied {
            // The local failure is already the one reported.
            return;
        }
        if failure.is_none() {
            let _changing = self
                .defaults
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            failure = self.complete_bootstrap().err();
        }
        // Only this step's own error is cleared: a route may have recorded
        // another (an activation failure) while the uploader answered.
        match failure {
            Some(failure) => self.set_error(Some((&failure).into())),
            None => self.clear_error_if("sharing_failed"),
        }
    }

    /// Whether the core will put `session` on the relay by itself:
    /// automatic activation is on, there is a workspace to join, and
    /// activation's own check admits this session.
    pub async fn auto_activates(&self, session: &DiscoveredSession) -> bool {
        let settings = self
            .core
            .store
            .read(crate::relay::agents::auto_activation::ActivationSettings::of);
        let forced = self.core.forced_repositories();
        self.core.workspace().is_some()
            && (crate::relay::agents::auto_activation::activation_applies(
                &settings,
                session.target.kind,
            ) || crate::relay::repositories::matched(&forced, session.directory.as_deref())
                .is_some())
            && {
                let directory = self.core.plugins.sessions.clone();
                let session = session.clone();
                tokio::task::spawn_blocking(move || directory.auto_activates(&session))
                    .await
                    .unwrap_or(false)
            }
    }
}

fn invalid_integration() -> OutboundError {
    OutboundError::new(
        400,
        "invalid_integration",
        "provider and a non-empty resource are required.",
    )
}

/// The path glob of a finished subscription `registration` already holds for
/// this resource, however the resource is spelled. Asking for it again
/// succeeds: an agent subscribes after every pull request it opens, and a
/// retried command must not read as a failure. A subscription still being
/// made or ended is not held; the core decides that request.
#[cfg(test)]
fn held_subscription(
    registration: &Registration,
    provider: &str,
    resource: &str,
) -> Option<String> {
    integration_requests::held_subscription_events(registration, provider, resource, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    // test_setup_routes_bootstrap_before_registration_and_cover_the_contract
    // (the preparing wording) and AppModel's agentSetupPreparation.
    #[test]
    fn preparing_names_its_phase_and_when_to_poll() {
        let account =
            json!({"state": "preparing", "phase": "reusing_existing_login", "reused_login": true});
        let answer = preparing(&account);
        assert_eq!(answer["phase"], "reusing_existing_login");
        assert_eq!(answer["message"], "Reusing an existing Agent Relay login.");
        assert_eq!(answer["poll_after_seconds"], 3);
        assert_eq!(answer["reused_login"], true);
        let scanning = preparing(&json!({
            "state": "preparing",
            "reused_login": true,
            "progress": {"phase": "scan", "source": "codex", "processed_files": 3, "total_files": 9, "sessions_captured": 1},
        }));
        assert_eq!(scanning["phase"], "preparing_local_sessions");
        assert_eq!(
            scanning["message"],
            "Reused an existing Agent Relay login; preparing the local session catalog for automatic uploads."
        );
        assert_eq!(scanning["progress"]["total_files"], 9);
    }

    #[test]
    fn a_signed_in_answer_carries_the_workspace_and_no_credential() {
        let answer = signed_in_response(&json!({
            "state": "signed_in", "workspace_id": "5058", "workspace_name": "Acme", "reused_login": false,
        }));
        assert_eq!(
            answer,
            json!({"status": "signed_in", "workspace": {"id": "5058", "name": "Acme"}, "reused_login": false})
        );
    }
    #[test]
    fn only_a_finished_subscription_of_this_session_is_already_held() {
        use crate::relay::store::Integration;
        let glob = "/github/repos/acme/api/pulls/42/**";
        let holding = |ready: Option<bool>, terminal: Option<bool>| {
            let mut registration: Registration = serde_json::from_value(json!({
                "name": "reviewer",
                "agentID": "agent_1",
                "target": {"kind": "codex", "id": "s1"},
                "title": "reviewer",
                "baseURL": "https://relay.example",
                "registeredAt": "2026-10-01T00:00:00Z",
            }))
            .unwrap();
            let mut entry = Integration::new("github", "acme/api#42", "rw_1");
            entry.path_glob = Some(glob.into());
            entry.ready = ready;
            entry.terminal = terminal;
            registration.integrations = Some(vec![entry]);
            registration
        };
        let held = holding(Some(true), None);
        let mut filtered = held.clone();
        filtered.integrations.as_mut().unwrap()[0].event_types = Some(vec!["issue.created".into()]);
        assert!(held_subscription(&filtered, "github", "acme/api#42").is_none());
        assert!(integration_requests::held_subscription_events(
            &filtered,
            "github",
            "acme/api#42",
            &["issue.created".into()]
        )
        .is_some());
        assert!(integration_requests::held_subscription_events(
            &held,
            "github",
            "acme/api#42",
            &["issue.created".into()]
        )
        .is_none());
        // Every spelling of the pull request names the one subscription.
        for resource in [
            "acme/api#42",
            "https://github.com/acme/api/pull/42",
            "https://github.com/acme/api/pull/42/files#diff-1",
            glob,
        ] {
            assert_eq!(
                held_subscription(&held, "github", resource).as_deref(),
                Some(glob),
                "{resource}"
            );
        }
        // Another pull request, the whole repository, another provider and an
        // unreadable resource are not held.
        for (provider, resource) in [
            ("github", "acme/api#43"),
            ("github", "acme/api"),
            ("github", "other/api#42"),
            ("linear", glob),
            ("github", "https://example.com/acme/api/pull/42"),
        ] {
            assert_eq!(
                held_subscription(&held, provider, resource),
                None,
                "{resource}"
            );
        }
        // One still being made, or ended by its pull request closing, goes to
        // the core rather than being reported as held.
        for unfinished in [
            holding(None, None),
            holding(Some(false), None),
            holding(Some(true), Some(true)),
        ] {
            assert_eq!(
                held_subscription(&unfinished, "github", "acme/api#42"),
                None
            );
        }
        let mut none = holding(Some(true), None);
        none.integrations = None;
        assert_eq!(held_subscription(&none, "github", "acme/api#42"), None);
    }
}

/// Whether any session can still wait for automatic activation: there is a
/// workspace, and automatic activation is on or the organization forces
/// some repositories (which join with it off).
fn may_be_outstanding(auto_activates: bool, forced: bool, workspace: bool) -> bool {
    workspace && (auto_activates || forced)
}

#[cfg(test)]
mod forced_activation_gate_tests {
    use super::may_be_outstanding;

    #[test]
    fn forced_repositories_keep_activation_outstanding_with_it_off() {
        assert!(may_be_outstanding(false, true, true));
        assert!(may_be_outstanding(true, false, true));
        assert!(!may_be_outstanding(false, false, true));
        assert!(!may_be_outstanding(true, true, false));
    }
}
