//! A stand-in account for tests of the core, and of builds on it, that need
//! usage reports but no sign-in.

use crate::relay::client::WorkspaceInfo;
use crate::relay::daemon::{AccountPlugin, Core};
use crate::relay::outbound::{Outbound, OutboundError, Request};
use crate::relay::usage::UsageEvent;
use crate::relay::workspace::Workspace;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::sync::Arc;

pub struct TestAccount {
    /// Optional stand-in for a private build's session route.
    pub session_route: Option<fn(i32, u32, &Request) -> Option<Result<Value, OutboundError>>>,
    /// Every usage report, in order.
    pub usage: Arc<std::sync::Mutex<Vec<UsageEvent>>>,
    /// The account's automatic-activation default
    /// ([`AccountPlugin::auto_activate_by_default`]).
    pub auto_activate_by_default: bool,
    /// Whether Cursor chats' hosted MCP calls are attested
    /// ([`AccountPlugin::cursor_calls_attested`]).
    pub cursor_calls_attested: bool,
    /// The hosted MCP link time reported for every agent
    /// ([`AccountPlugin::mcp_linked_at`]).
    pub mcp_linked_at: Option<String>,
    /// The shared folder builds claim sessions in
    /// ([`AccountPlugin::auto_activation_claims_dir`]).
    pub auto_activation_claims_dir: Option<std::path::PathBuf>,
    /// How often the core reported changed agents
    /// ([`AccountPlugin::agents_changed`]).
    pub agents_changed: Arc<std::sync::atomic::AtomicUsize>,
}

impl TestAccount {
    pub fn new() -> TestAccount {
        TestAccount {
            session_route: None,
            usage: Default::default(),
            auto_activate_by_default: false,
            cursor_calls_attested: false,
            mcp_linked_at: None,
            auto_activation_claims_dir: None,
            agents_changed: Default::default(),
        }
    }

    pub fn into_plugin(self) -> Arc<dyn AccountPlugin> {
        Arc::new(self)
    }
}

impl AccountPlugin for TestAccount {
    fn attach(&self, _core: &Arc<Core>) {}

    fn run(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn report(&self) -> Value {
        json!({"state": "signed_out"})
    }

    fn maintain(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn recover_workspace_key<'a>(
        &'a self,
        _refused: &'a Workspace,
        _workspace_id: &'a str,
    ) -> BoxFuture<'a, Option<(Workspace, WorkspaceInfo)>> {
        Box::pin(async { None })
    }

    fn agents_changed(&self, _core: &Arc<Core>) {
        self.agents_changed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn mcp_linked_at(&self, _agent_id: &str) -> Option<String> {
        self.mcp_linked_at.clone()
    }

    fn cursor_calls_attested(&self) -> bool {
        self.cursor_calls_attested
    }

    fn cloud_identity_sync(&self, _core: &Core) -> Value {
        Value::Null
    }

    fn refresh_tools(&self, _core: &Core) -> Vec<String> {
        Vec::new()
    }

    fn session_route<'a>(
        &'a self,
        _outbound: &'a Outbound,
        pid: i32,
        uid: u32,
        request: &'a Request,
    ) -> Option<BoxFuture<'a, Result<Value, OutboundError>>> {
        let answer = (self.session_route?)(pid, uid, request)?;
        Some(Box::pin(async move { answer }))
    }

    fn site_url(&self) -> String {
        crate::relay::links::built_in_site_url().into()
    }

    fn person_changed_settings(&self, _changes: &serde_json::Map<String, Value>) {}

    fn record_usage(&self, event: UsageEvent) {
        self.usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
    }

    fn auto_activate_by_default(&self) -> bool {
        self.auto_activate_by_default
    }

    fn auto_activation_claims_dir(&self, _home: &std::path::Path) -> Option<std::path::PathBuf> {
        self.auto_activation_claims_dir.clone()
    }

    fn as_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
        self
    }
}
