//! Built-in runtime capabilities. A provider scans its shared store once and
//! classifies the evidence for each exact target. Only a managed runtime
//! carries a control channel. A message route or a status never grants one.
use super::{
    messaging::{MessagePayload, MessagingHarness, MessagingRegistry},
    sessions::SessionFacet,
};
use crate::relay::{
    contract::agents::SessionNavigation,
    daemon::Core,
    local::{LocalInjector, LocalSessions},
    process::ProcessInfo,
    session_status::{Requests, WorkObservation},
    sessions::SessionPartition,
    store::{Registration, Target},
};
use std::sync::Arc;

/// E is native evidence. The engine never needs to know its format.
pub(crate) struct Runtime<E> {
    pub id: &'static str,
    pub messaging: fn(Arc<LocalInjector>, &'static str) -> Arc<dyn MessagingHarness>,
    pub status: Option<fn(&E) -> WorkObservation>,
    pub approvals: Option<&'static ApprovalChannel>,
    pub navigation: Option<fn(&LocalSessions, &Target, &ProcessInfo) -> SessionNavigation>,
}

impl<E> Runtime<E> {
    pub fn plan(
        &self,
        local: &LocalSessions,
        target: &Target,
        process: &ProcessInfo,
    ) -> SessionNavigation {
        let Some(plan) = self.navigation else {
            return SessionNavigation::unavailable();
        };
        let mut result = plan(local, target, process);
        if result.action == crate::relay::contract::agents::SessionNavigationAction::FocusTerminal {
            result.tty = local
                .processes()
                .terminal_path(process.pid)
                .filter(|p| p.starts_with("/dev"))
                .and_then(|p| p.into_os_string().into_string().ok())
                .filter(|s| !s.chars().any(char::is_control));
        }
        if result.pid.is_some() {
            result.runtime = Some(self.id.to_owned());
        }
        result
    }
}

/// The catalog owns classification. Build all transports once for a full
/// registry, or just the selected provider's transports on direct injection.
pub(crate) fn routes<E: 'static>(
    runtimes: &'static [&'static Runtime<E>],
    partition: SessionPartition,
    local: Arc<LocalInjector>,
    select: impl Fn(&LocalInjector, &Target, Option<&MessagePayload>) -> Option<&'static Runtime<E>>
        + Send
        + Sync
        + 'static,
) -> MessagingRegistry {
    let mut routes = MessagingRegistry::new();
    for runtime in runtimes {
        let route = (runtime.messaging)(local.clone(), runtime.id);
        debug_assert_eq!(route.runtime_id(), runtime.id);
        routes = routes.with_harness(route);
    }
    routes.select_partition(partition, move |target, payload| {
        if payload
            .and_then(MessagePayload::registration)
            .is_some_and(|r| r.target != *target)
        {
            return None;
        }
        select(&local, target, payload).map(|r| r.id)
    })
}

/// Some runtimes are fully identified by kind. A provider may batch
/// observations of several kinds. Only requested targets are published.
pub(crate) trait KindEvidence: Sized + 'static {
    fn collect(
        _local: &LocalSessions,
        _targets: &[&Target],
    ) -> std::collections::HashMap<Target, (i64, Self)> {
        Default::default()
    }
    fn owner(_local: &LocalSessions, _target: &Target) -> Option<ProcessInfo> {
        None
    }
}

impl KindEvidence for std::convert::Infallible {}

impl<E> Runtime<E> {
    pub(crate) const fn observing(mut self, map: fn(&E) -> WorkObservation) -> Self {
        self.status = Some(map);
        self
    }

    pub(crate) const fn terminal(mut self) -> Self {
        self.navigation = Some(|_, _, p| SessionNavigation::terminal(p));
        self
    }

    pub(crate) const fn transport(
        kind: crate::relay::store::SessionKind,
        messaging: fn(Arc<LocalInjector>, &'static str) -> Arc<dyn MessagingHarness>,
    ) -> Self {
        Self {
            id: kind.as_str(),
            messaging,
            status: None,
            approvals: None,
            navigation: None,
        }
    }
}

/// Catalog for providers whose existing target kind selects the transport.
/// All discovery and delivery checks remain with the original provider.
pub(crate) struct KindSessions<E: KindEvidence = std::convert::Infallible> {
    pub partition: SessionPartition,
    pub discover: fn(&LocalSessions) -> Option<Vec<crate::relay::sessions::DiscoveredSession>>,
    pub runtimes: &'static [&'static Runtime<E>],
}

impl<E: KindEvidence> KindSessions<E> {
    fn runtime(&self, target: &Target) -> Option<&'static Runtime<E>> {
        self.runtimes
            .iter()
            .copied()
            .find(|r| r.id == target.kind.as_str())
    }
}

impl<E: KindEvidence> SessionFacet for KindSessions<E> {
    fn work(
        &self,
        local: &LocalSessions,
        targets: &[&Target],
    ) -> std::collections::HashMap<Target, WorkObservation> {
        super::sessions::current(self.timed_work(local, targets, crate::relay::state::now_ms()))
    }

    fn timed_work(
        &self,
        local: &LocalSessions,
        targets: &[&Target],
        _: i64,
    ) -> std::collections::HashMap<Target, (i64, WorkObservation)> {
        let mut evidence = E::collect(local, targets);
        targets
            .iter()
            .copied()
            .filter_map(|target| {
                let map = self.runtime(target)?.status?;
                let (at, sample) = evidence.remove(target)?;
                Some((target.clone(), (at, map(&sample))))
            })
            .collect()
    }

    fn discover(
        &self,
        local: &LocalSessions,
    ) -> Option<Vec<crate::relay::sessions::DiscoveredSession>> {
        (self.discover)(local)
    }

    fn messaging(&self, local: Arc<LocalInjector>) -> MessagingRegistry {
        let runtimes = self.runtimes;
        routes(runtimes, self.partition, local, move |_, target, _| {
            runtimes
                .iter()
                .copied()
                .find(|r| r.id == target.kind.as_str())
        })
    }
}

impl<E: KindEvidence> BuiltinSessions for KindSessions<E> {
    fn navigate(&self, local: &LocalSessions, target: &Target) -> SessionNavigation {
        let unavailable = SessionNavigation::unavailable;
        let Some(runtime) = self.runtime(target).filter(|r| r.navigation.is_some()) else {
            return unavailable();
        };
        let Some(owner) = E::owner(local, target) else {
            return unavailable();
        };
        let plan = runtime.plan(local, target, &owner);
        // A terminal without an exact device cannot be selected safely.
        if plan.tty.is_none() || E::owner(local, target) != Some(owner) {
            return unavailable();
        }
        plan
    }

    fn partition(&self) -> SessionPartition {
        self.partition
    }
}

/// Only the built-in catalog participates in these privileged operations.
/// Linked legacy facets continue to use their existing isolated protocol.
pub(crate) trait BuiltinSessions: SessionFacet {
    fn partition(&self) -> SessionPartition;

    /// Native mobile tickets live in a distinct, process-bound namespace.
    /// A ticket is checked before any managed request can consume the reply.
    fn mobile_reply<'a>(
        &self,
        _core: &'a Core,
        _registration: &'a Registration,
        _delivery: &'a crate::relay::delivery::policy::Delivery,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::relay::spawn::drive::OwnerReply>> {
        Box::pin(std::future::ready(None))
    }
    fn channel(&self, _target: &Target) -> Option<&'static ApprovalChannel> {
        None
    }
    fn navigate(&self, _local: &LocalSessions, _target: &Target) -> SessionNavigation {
        SessionNavigation::unavailable()
    }
}

pub(crate) fn catalog(target: &Target) -> Option<&'static dyn BuiltinSessions> {
    let partition = SessionPartition::for_target(target);
    super::BUILTINS
        .iter()
        .find(|r| r.sessions.partition() == partition)
        .map(|r| r.sessions)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyResult {
    Answered,
    Unauthorized,
    Unknown,
    InvalidChoice,
}

pub(crate) enum ReplyDecision {
    Approve,
    Deny,
    Choose(usize),
}

pub(crate) struct ApprovalChannel {
    pub label: &'static str,
    pub watch: fn(&Core, &Registration),
    pub recover_on_restart: bool,
    pub pending: fn(&str) -> Requests,
    pub open: fn(&str, &str) -> Option<bool>,
    pub answer: fn(&str, &str, Option<&str>, Option<&str>, bool) -> ReplyResult,
    pub choose: fn(&str, &str, Option<&str>, Option<&str>, usize) -> ReplyResult,
    pub requires_native_input: bool,
    pub check_process: bool,
}

impl ApprovalChannel {
    pub fn for_spawn(registration: &Registration) -> Option<&'static Self> {
        let target = &registration.target;
        let spawn = registration.spawn.as_ref()?;
        if spawn.taken_over_at.is_some() || registration.archived_at.is_some() {
            return None;
        }
        let entry = super::BUILTINS.iter().find(|r| {
            r.sessions.partition().contains(target)
                && r.builtin
                    .as_ref()
                    .is_some_and(|b| b.descriptor.id.name() == spawn.harness)
        })?;
        entry.sessions.channel(target)
    }

    pub fn for_registration(core: &Core, registration: &Registration) -> Option<&'static Self> {
        let channel = Self::for_spawn(registration)?;
        let target = &registration.target;
        (!channel.requires_native_input || core.plugins.spawner.native_input(target))
            .then_some(channel)
    }

    pub async fn open_request(
        &self,
        core: &Core,
        registration: &Registration,
        reference: &str,
    ) -> Option<bool> {
        let approvable = (self.open)(&registration.target.id, reference)?;
        if self.check_process {
            if let Some(process) = registration.spawn.as_ref()?.process {
                let spawner = core.plugins.spawner.clone();
                let target = registration.target.clone();
                if !tokio::task::spawn_blocking(move || spawner.alive(&target, Some(&process)))
                    .await
                    .ok()?
                {
                    return None;
                }
            }
        }
        Some(approvable)
    }

    pub fn reply(
        &self,
        id: &str,
        reference: &str,
        sender: Option<&str>,
        allowed: &str,
        decision: ReplyDecision,
    ) -> ReplyResult {
        match decision {
            ReplyDecision::Choose(n) => (self.choose)(id, reference, sender, Some(allowed), n),
            d => (self.answer)(
                id,
                reference,
                sender,
                Some(allowed),
                matches!(d, ReplyDecision::Approve),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::{codex::app_server::drive, harness::claude::requests, store::SessionKind};
    use serde_json::json;

    #[test]
    fn same_id_never_crosses_request_stores_or_accepts_replays() {
        let id = "runtime-approval-isolation";
        let claude = Target::new(SessionKind::ClaudeTerminal, id);
        let codex = Target::new(SessionKind::Codex, id);
        let cloud = Target::new(SessionKind::ClaudeCloud, id);
        assert!(catalog(&cloud).unwrap().channel(&cloud).is_none());
        let a = catalog(&claude).unwrap().channel(&claude).unwrap();
        let b = catalog(&codex).unwrap().channel(&codex).unwrap();
        assert!(requests::register(id,&json!({
            "request_id":"abc","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{}}
        })).is_none());
        let one = requests::unforwarded(id).pop().unwrap().reference;
        let two = drive::open_request(
            id,
            json!({"id":775,"method":"item/permissions/requestApproval","params":{"threadId":id}}),
        )
        .reference;
        for (controller, own, other) in [(a, &one, &two), (b, &two, &one)] {
            assert!((controller.pending)(id).approval);
            assert_eq!((controller.open)(id, own), Some(true));
            assert_eq!((controller.open)(id, other), None);
            let approve = |session: &str, reference: &str, sender: &str| {
                controller.reply(
                    session,
                    reference,
                    Some(sender),
                    "owner",
                    ReplyDecision::Approve,
                )
            };
            assert_eq!(approve("elsewhere", own, "owner"), ReplyResult::Unknown);
            assert_eq!(approve(id, other, "owner"), ReplyResult::Unknown);
            assert_eq!(approve(id, own, "peer"), ReplyResult::Unauthorized);
            assert_eq!(approve(id, own, "owner"), ReplyResult::Answered);
            assert_eq!(approve(id, own, "owner"), ReplyResult::Unknown);
            assert!(!(controller.pending)(id).approval);
        }
        requests::forget(id);
        drive::expire(&two);
    }
}
