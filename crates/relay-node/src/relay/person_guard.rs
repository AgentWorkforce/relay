//! Keeps agent sessions on this computer from writing as the person through
//! the bridge.
//!
//! The bridge admits any process of this user, and `messages.send` and
//! `agents.test_message` send as the signed-in person, while
//! the methods in `PERSON_CONTROL_METHODS` change any agent, session or
//! delivery choice of the person's by name. A process the session
//! directory places inside a registered agent session (the same peer-process
//! walk the relay-send socket names its caller with) is refused those
//! methods (and told to send as its own agent instead), and so is a process
//! under an agent process of this user's whose one session cannot be named
//! (an OpenCode holding two sessions, say, under an Apple `curl` that hides
//! its tag): when in doubt, the guard refuses. A process outside every agent,
//! and a client the platform reports no pid for, are served as before.
//!
//! This is a guard, not a boundary: a process of this user outside every
//! agent, or one using the stored sign-in directly, is not stopped by it.

use crate::relay::daemon::{CallContext, Core};
use crate::relay::delegation::{is_approval_id, Action, Redeemed};
use crate::relay::outbound::caller_session;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::sessions::{CallerMiss, DiscoveredSession};
use serde_json::Value;

/// What a person send's caller is to the guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caller {
    /// Outside every agent session, or not identifiable: served as before.
    Person,
    /// Inside a registered agent session, a live session whose own file
    /// does not parse, or under an agent process whose one session cannot be
    /// named, so its registration cannot be ruled out.
    Session,
}

async fn caller(core: &Core, context: &CallContext) -> Caller {
    // A client the platform reports no pid for, and the core's own calls
    // (`server::call`), are served as before: the bridge admits only this
    // user, and refusing them would break the app where `LOCAL_PEERPID`
    // fails.
    let Some(pid) = context.peer_pid else {
        return Caller::Person;
    };
    let directory = core.plugins.sessions.clone();
    match tokio::task::spawn_blocking(move || directory.caller_for_person_guard(pid))
        .await
        .unwrap_or(Err(CallerMiss::Unattributed))
    {
        Ok(session) => {
            let registered = core
                .once_spawns_save(|store| store.registration_for(&session.target).map(|_| ()))
                .await
                .is_some();
            if registered {
                Caller::Session
            } else {
                Caller::Person
            }
        }
        Err(
            CallerMiss::Unreadable(_)
            | CallerMiss::Unattributed
            | CallerMiss::Contested(_)
            | CallerMiss::CodexHistoryUnavailable
            | CallerMiss::CodexWitness(_),
        ) => Caller::Session,
        Err(CallerMiss::NotASession) => Caller::Person,
    }
}

/// The bridge methods that change the person's agents, sessions or delivery
/// choices by name (`admit_person_control`), refused from inside an agent
/// session before they are dispatched (`server::call_from`). A session changes
/// only its own registration, webhook, subscriptions and settings, through
/// the relay-send socket, which names it from the kernel.
///
/// Left open on purpose: `spawn.*`, where a session names itself as the
/// caller (`caller_name`) and the core checks that registration; and
/// `settings.set`, which `relay init` and the desktop setup run from inside
/// a session, and whose person-only settings an agent can only turn off
/// over the socket.
pub const PERSON_CONTROL_METHODS: [&str; 21] = [
    "agents.register",
    "agents.unregister",
    "agents.end",
    "agents.rename",
    "agents.reply_setting",
    "agents.take_over",
    "agents.webhook.create",
    "agents.webhook.revoke",
    "agents.integrations.subscribe",
    "agents.integrations.unsubscribe",
    "agents.integrations.clean_up",
    "claude_delivery.restrict",
    "claude_delivery.session",
    "claude_delivery.sender",
    "claude_delivery.approve",
    "claude_delivery.dismiss",
    "sessions.title.set",
    "sessions.existing.register",
    "sessions.managed.launch",
    "fleet.release",
    "openclaw.relay_tools.connect",
];

/// Refuses a call that changes the person's agents, sessions or delivery
/// choices (`PERSON_CONTROL_METHODS`) when it comes from inside an agent
/// session on this computer, on the same terms as `admit_person_send`.
pub async fn admit_person_control(core: &Core, context: &CallContext) -> Result<(), RpcError> {
    match caller(core, context).await {
        Caller::Person => Ok(()),
        Caller::Session => Err(RpcError::new(
            ErrorKind::Refused,
            "This call changes the person's agents, and it comes from inside an agent \
             session on this computer. Ask the person to make this change in Agent Relay, \
             or use `agent-relay-probe` for the session's own registration. To end a spawned agent, \
             supply owner_approval.approval_ref to agents.end (or `agent-relay-probe end`).",
        )),
    }
}

/// The exact Cloud action for ending a locally spawned agent. Use the stable
/// registration id, rather than a mutable display name, in the approval.
pub fn end_action(agent_id: &str) -> Action {
    Action {
        class: "destructive".into(),
        target: format!("agents.end:{agent_id}"),
        conditions: Vec::new(),
        note: None,
    }
}

/// Only a named, registered session can spend its approval on `agents.end`.
/// An unattributed process cannot borrow the person's authority or an agent's
/// credential. Cloud checks the exact action and consumes it before dispatch.
pub async fn admit_agent_end(
    core: &Core,
    context: &CallContext,
    raw: &Value,
) -> Result<Option<String>, RpcError> {
    let refused = || {
        RpcError::new(
            ErrorKind::Refused,
            "An agent session may call agents.end only with owner_approval.approval_ref \
         redeemed for the exact destructive agents.end:<agent-id> action.",
        )
    };
    let Some(pid) = context.peer_pid else {
        return Ok(None);
    };
    let session = match caller_session(core, pid).await {
        Ok(session) => session,
        Err(CallerMiss::NotASession) => return Ok(None),
        Err(_) => return Err(refused()),
    };
    redeem_agent_end_for_session(core, &session, raw)
        .await
        .map(Some)
}

/// Redeem after a caller was already identified from its peer process. The
/// session socket uses its first, authorized lookup here, without repeating
/// attribution and risking a person fallback if that lookup changes.
pub async fn redeem_agent_end_for_session(
    core: &Core,
    session: &DiscoveredSession,
    raw: &Value,
) -> Result<String, RpcError> {
    let refused = || {
        RpcError::new(
            ErrorKind::Refused,
            "An agent session may call agents.end only with owner_approval.approval_ref \
         redeemed for the exact destructive agents.end:<agent-id> action.",
        )
    };
    let approval = raw
        .get("owner_approval")
        .and_then(Value::as_object)
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("approval_ref"))
        .and_then(Value::as_str)
        .filter(|id| is_approval_id(id))
        .ok_or_else(refused)?;
    let name = raw
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(refused)?;
    let own_registration = core
        .once_spawns_save(|store| store.registration_for(&session.target).cloned())
        .await
        .ok_or_else(refused)?;
    let (identity, token) = core
        .agent_credential(&own_registration.name)
        .ok_or_else(refused)?;
    let received_by = core.delegation_recipients.of(approval);
    let (identity, token) =
        crate::relay::outbound::delegation_identity(identity, token, &received_by);
    if identity.target != session.target {
        return Err(refused());
    }
    let ended = core
        .store
        .read(|store| store.registration_named(name).cloned())
        .ok_or_else(refused)?;
    let action = end_action(&ended.agent_id);
    match core
        .redeem_delegation(&identity, &token, approval, &action)
        .await
    {
        Redeemed::Ok { consumed: true, .. } => Ok(ended.agent_id),
        _ => Err(refused()),
    }
}

/// Refuses a call that would write as the person when it comes from inside
/// an agent session on this computer. Bridge methods that send as the person
/// call this first; a build's own such methods can too.
pub async fn admit_person_send(core: &Core, context: &CallContext) -> Result<(), RpcError> {
    match caller(core, context).await {
        Caller::Person => Ok(()),
        Caller::Session => Err(RpcError::new(
            ErrorKind::Refused,
            "This call sends as the person, and it comes from inside an agent session on \
             this computer. Send as the session's own agent instead, with \
             `agent-relay-probe send` (the relay-send socket's /send route).",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::cloud_session::{CloudAccess, CloudAccount, CloudError};
    use crate::relay::daemon::{Config, Plugins};
    use crate::relay::delivery::DeliveryTiming;
    use crate::relay::paths::CorePaths;
    use crate::relay::push::PushTiming;
    use crate::relay::sessions::{DiscoveredSession, SessionDirectory, UnreadableSessionFile};
    use crate::relay::store::{Registration, SessionKind, Target};
    use futures_util::future::BoxFuture;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    struct RedeemCloud {
        answer: Mutex<Value>,
        calls: Mutex<Vec<Value>>,
    }

    impl CloudAccess for RedeemCloud {
        fn account(&self) -> Option<CloudAccount> {
            Some(CloudAccount {
                site_url: "https://cast.test".into(),
                workspace_id: "ws_1".into(),
                user_id: None,
            })
        }

        fn agent_owner(&self) -> Option<crate::relay::cloud_session::AgentOwner> {
            None
        }

        fn request(
            &self,
            _: &'static str,
            _: String,
            body: Option<Value>,
        ) -> BoxFuture<'_, Result<Value, CloudError>> {
            self.calls.lock().unwrap().push(body.unwrap_or_default());
            let answer = self.answer.lock().unwrap().clone();
            Box::pin(async move { Ok(answer) })
        }
    }

    const REGISTERED: i32 = 4101;
    const UNREGISTERED: i32 = 4102;
    const UNREADABLE: i32 = 4103;
    const OUTSIDE: i32 = 4104;
    const UNATTRIBUTED: i32 = 4105;
    const CODEX_HISTORY_UNAVAILABLE: i32 = 4106;
    const NESTED_OPENCODE: i32 = 4107;

    /// Callers by pid, and every pid the guard asked about.
    #[derive(Default)]
    struct Callers {
        sessions: HashMap<i32, DiscoveredSession>,
        asked: Mutex<Vec<i32>>,
        vanish_after_first: bool,
    }

    impl SessionDirectory for Callers {
        fn sessions(&self) -> Vec<DiscoveredSession> {
            self.sessions.values().cloned().collect()
        }

        fn caller(&self, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
            let mut asked = self.asked.lock().unwrap();
            asked.push(pid);
            if self.vanish_after_first && asked.len() > 1 {
                return Err(CallerMiss::NotASession);
            }
            drop(asked);
            if pid == UNREADABLE {
                return Err(CallerMiss::Unreadable(UnreadableSessionFile {
                    path: "/tmp/sessions/4100.json".into(),
                    pid: 4100,
                    error: "expected value".into(),
                }));
            }
            if pid == UNATTRIBUTED {
                return Err(CallerMiss::Unattributed);
            }
            if pid == CODEX_HISTORY_UNAVAILABLE {
                return Err(CallerMiss::CodexHistoryUnavailable);
            }
            self.sessions
                .get(&pid)
                .cloned()
                .ok_or(CallerMiss::NotASession)
        }

        fn caller_for_person_guard(&self, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
            if pid == NESTED_OPENCODE {
                return Err(CallerMiss::Unattributed);
            }
            self.caller(pid)
        }
    }

    fn session(id: &str) -> DiscoveredSession {
        DiscoveredSession {
            target: Target::new(SessionKind::Codex, id),
            title: id.into(),
            directory: Some("/Users/me/Projects/api".into()),
            updated_at_ms: None,
            live: true,
            host: None,
            holder: None,
        }
    }

    fn core_with_cloud(
        home: &std::path::Path,
        callers: Arc<Callers>,
        cloud: Arc<RedeemCloud>,
    ) -> Arc<Core> {
        core_with_cloud_and_account(home, callers, cloud, None)
    }

    fn core_with_cloud_and_account(
        home: &std::path::Path,
        callers: Arc<Callers>,
        cloud: Arc<RedeemCloud>,
        account: Option<Arc<dyn crate::relay::daemon::AccountPlugin>>,
    ) -> Arc<Core> {
        let config = Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app-data"),
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        };
        let plugins = Plugins {
            sessions: callers,
            cloud,
            account,
            ..Plugins::default()
        };
        let core = Core::with_plugins(config, plugins).0;
        let registration: Registration = serde_json::from_value(json!({
            "name": "codex-api",
            "agentID": "a_1",
            "target": {"kind": "codex", "id": "registered-thread"},
            "baseURL": "https://cast.test",
            "registeredAt": "2026-11-01T12:00:00Z",
        }))
        .unwrap();
        core.store
            .update(|store| {
                store.registrations.push(registration);
                store.tokens.insert(
                    "codex-api".into(),
                    crate::relay::workspace::Secret::new("at_own"),
                );
            })
            .unwrap();
        core
    }

    fn core(home: &std::path::Path, callers: Arc<Callers>) -> Arc<Core> {
        core_with_cloud(home, callers, Arc::new(RedeemCloud::default()))
    }

    fn from(pid: Option<i32>) -> CallContext {
        CallContext {
            peer_pid: pid,
            connection_id: Some(1),
        }
    }

    #[tokio::test]
    async fn only_a_caller_inside_a_registered_or_unreadable_session_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers {
            sessions: HashMap::from([
                (REGISTERED, session("registered-thread")),
                (UNREGISTERED, session("other-thread")),
            ]),
            ..Callers::default()
        });
        let core = core(home.path(), callers.clone());

        let refused = admit_person_send(&core, &from(Some(REGISTERED)))
            .await
            .unwrap_err();
        assert_eq!(refused.data.kind, ErrorKind::Refused);
        assert!(refused.message.contains("agent-relay-probe send"));
        assert!(!refused.message.contains("registered-thread"));
        assert_eq!(
            caller(&core, &from(Some(UNREADABLE))).await,
            Caller::Session
        );
        assert_eq!(
            caller(&core, &from(Some(UNREGISTERED))).await,
            Caller::Person
        );
        assert_eq!(caller(&core, &from(Some(OUTSIDE))).await, Caller::Person);
        admit_person_send(&core, &from(Some(OUTSIDE)))
            .await
            .unwrap();
        assert_eq!(
            *callers.asked.lock().unwrap(),
            [REGISTERED, UNREADABLE, UNREGISTERED, OUTSIDE, OUTSIDE]
        );
    }

    #[tokio::test]
    async fn an_attributed_nested_reply_does_not_admit_a_person_action() {
        let home = tempfile::tempdir().unwrap();
        let mut inner = session("ses_inner");
        inner.target.kind = SessionKind::OpenCodeOpen;
        let core = core(
            home.path(),
            Arc::new(Callers {
                sessions: HashMap::from([(NESTED_OPENCODE, inner.clone())]),
                ..Callers::default()
            }),
        );
        assert_eq!(caller_session(&core, NESTED_OPENCODE).await.unwrap(), inner);
        let context = from(Some(NESTED_OPENCODE));
        assert!(admit_person_send(&core, &context).await.is_err());
        assert!(admit_person_control(&core, &context).await.is_err());
    }

    #[tokio::test]
    async fn a_caller_under_an_agent_whose_session_cannot_be_named_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers::default());
        let core = core(home.path(), callers.clone());
        assert_eq!(
            caller(&core, &from(Some(UNATTRIBUTED))).await,
            Caller::Session
        );
        let context = from(Some(UNATTRIBUTED));
        for (method, params) in [
            ("messages.send", json!({"to": "reviewer", "text": "hello"})),
            ("agents.test_message", json!({"name": "codex-api"})),
        ] {
            let refused = crate::relay::server::call_from(&core, &context, method, params)
                .await
                .unwrap_err();
            assert_eq!(refused.data.kind, ErrorKind::Refused, "{method}");
            assert!(
                refused.message.contains("agent-relay-probe send"),
                "{method}"
            );
        }
        admit_person_send(&core, &from(Some(OUTSIDE)))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn missing_codex_history_never_grants_the_persons_authority() {
        let home = tempfile::tempdir().unwrap();
        let core = core(home.path(), Arc::new(Callers::default()));
        let context = from(Some(CODEX_HISTORY_UNAVAILABLE));
        assert_eq!(caller(&core, &context).await, Caller::Session);
        assert!(admit_person_send(&core, &context).await.is_err());
        assert!(admit_person_control(&core, &context).await.is_err());
    }

    #[tokio::test]
    async fn agent_changes_by_name_are_refused_from_inside_a_session() {
        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers {
            sessions: HashMap::from([(REGISTERED, session("registered-thread"))]),
            ..Callers::default()
        });
        let core = core(home.path(), callers.clone());
        let params = |method: &str| match method {
            "agents.register" => {
                json!({"target": {"kind": "codex", "id": "other-thread"}, "name": "taken"})
            }
            "agents.rename" => json!({"name": "codex-api", "new_name": "renamed"}),
            _ => json!({"name": "codex-api"}),
        };
        for pid in [REGISTERED, UNATTRIBUTED, UNREADABLE] {
            let context = from(Some(pid));
            for method in PERSON_CONTROL_METHODS {
                let refused =
                    crate::relay::server::call_from(&core, &context, method, params(method))
                        .await
                        .unwrap_err();
                assert_eq!(refused.data.kind, ErrorKind::Refused, "{method} {pid}");
                assert!(
                    refused.message.contains("person's agents")
                        || (method == "agents.end"
                            && refused.message.contains("owner_approval.approval_ref")),
                    "{method}"
                );
            }
        }
        // Nothing changed: the registration is still there under its name.
        assert!(core
            .store
            .read(|store| store.registrations.iter().any(|r| r.name == "codex-api")));
        // From outside every session, and without a pid, the guard lets each
        // call through: it then fails or succeeds on its own terms, never as
        // the guard's refusal.
        admit_person_control(&core, &from(Some(OUTSIDE)))
            .await
            .unwrap();
        admit_person_control(&core, &from(None)).await.unwrap();
        for context in [from(Some(OUTSIDE)), from(None)] {
            for method in PERSON_CONTROL_METHODS {
                let served =
                    crate::relay::server::call_from(&core, &context, method, params(method)).await;
                assert!(
                    served
                        .err()
                        .is_none_or(|error| !error.message.contains("person's agents")),
                    "{method}"
                );
            }
        }
    }

    #[tokio::test]
    async fn agent_end_requires_redeemed_approval_for_the_exact_target() {
        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers {
            sessions: HashMap::from([
                (REGISTERED, session("registered-thread")),
                (UNREGISTERED, session("unregistered-thread")),
            ]),
            ..Callers::default()
        });
        let cloud = Arc::new(RedeemCloud::default());
        let core = core_with_cloud(home.path(), callers, cloud.clone());
        let other: Registration = serde_json::from_value(json!({
            "name": "other-agent", "agentID": "a_2",
            "target": {"kind": "codex", "id": "other-thread"},
            "baseURL": "https://cast.test", "registeredAt": "2026-11-01T12:00:00Z"
        }))
        .unwrap();
        core.store
            .update(|store| store.registrations.push(other))
            .unwrap();
        let context = from(Some(REGISTERED));
        let missing = json!({"name": "other-agent"});
        assert_eq!(
            admit_agent_end(&core, &context, &missing)
                .await
                .unwrap_err()
                .data
                .kind,
            ErrorKind::Refused
        );
        assert!(cloud.calls.lock().unwrap().is_empty());

        let unregistered = from(Some(UNREGISTERED));
        let approved =
            json!({"name": "other-agent", "owner_approval": {"approval_ref": "apv_7Q2abcdEF"}});
        assert!(admit_agent_end(&core, &unregistered, &approved)
            .await
            .is_err());
        assert!(cloud.calls.lock().unwrap().is_empty());

        *cloud.answer.lock().unwrap() = json!({"ok": false, "reason": "out_of_scope"});
        assert!(admit_agent_end(&core, &context, &approved).await.is_err());
        {
            let calls = cloud.calls.lock().unwrap();
            assert_eq!(calls[0]["recipient_agent_id"], "a_1");
            assert_eq!(
                calls[0]["action"],
                json!({"class": "destructive", "target": "agents.end:a_2"})
            );
        }

        *cloud.answer.lock().unwrap() = json!({"ok": true, "consumed": true});
        assert_eq!(
            admit_agent_end(&core, &context, &approved).await.unwrap(),
            Some("a_2".into())
        );
        *cloud.answer.lock().unwrap() = json!({"ok": true, "consumed": false});
        assert!(admit_agent_end(&core, &context, &approved).await.is_err());
        // The same receipt for a different target is checked against that
        // target; Cloud's out_of_scope verdict keeps it refused.
        *cloud.answer.lock().unwrap() = json!({"ok": false, "reason": "out_of_scope"});
        let wrong_target =
            json!({"name": "codex-api", "owner_approval": {"approval_ref": "apv_7Q2abcdEF"}});
        assert!(admit_agent_end(&core, &context, &wrong_target)
            .await
            .is_err());
        {
            let calls = cloud.calls.lock().unwrap();
            assert_eq!(calls.last().unwrap()["action"]["target"], "agents.end:a_1");
        }
        let changed = core
            .end_spawned_agent_if_id("other-agent", Some("a_1"))
            .await
            .unwrap_err();
        assert_eq!(changed.data.kind, ErrorKind::Refused);
    }

    #[tokio::test]
    async fn approved_stop_redeems_as_the_alias_that_received_it() {
        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers {
            sessions: HashMap::from([(REGISTERED, session("registered-thread"))]),
            ..Callers::default()
        });
        let cloud = Arc::new(RedeemCloud::default());
        let core = core_with_cloud(home.path(), callers, cloud.clone());
        core.store
            .update(|store| {
                store.registrations[0].alias = Some(
                    serde_json::from_value(json!({
                        "name": "codex-new", "agentID": "a_alias", "token": "at_alias",
                        "registeredAt": "2026-11-23T00:00:00Z"
                    }))
                    .unwrap(),
                );
            })
            .unwrap();
        let other: Registration = serde_json::from_value(json!({
            "name": "other-agent", "agentID": "a_2",
            "target": {"kind": "codex", "id": "other-thread"},
            "baseURL": "https://cast.test", "registeredAt": "2026-11-01T12:00:00Z"
        }))
        .unwrap();
        core.store
            .update(|store| store.registrations.push(other))
            .unwrap();
        core.delegation_recipients
            .remember("apv_7Q2abcdEF", "a_alias");
        *cloud.answer.lock().unwrap() = json!({"ok": true, "consumed": true});
        let raw =
            json!({"name": "other-agent", "owner_approval": {"approval_ref": "apv_7Q2abcdEF"}});
        assert_eq!(
            admit_agent_end(&core, &from(Some(REGISTERED)), &raw)
                .await
                .unwrap(),
            Some("a_2".into())
        );
        let calls = cloud.calls.lock().unwrap();
        assert_eq!(calls[0]["recipient_agent_id"], "a_alias");
        assert_eq!(calls[0]["recipient_token"], "at_alias");
    }

    struct Direct;
    impl crate::relay::setup::DirectDelivery for Direct {
        fn delivers_directly(&self) -> bool {
            false
        }
        fn managed_value(&self) -> Option<String> {
            None
        }
        fn user_choice(&self) -> Option<String> {
            None
        }
        fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn socket_end_keeps_its_first_verified_caller_when_attribution_disappears() {
        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers {
            sessions: HashMap::from([(REGISTERED, session("registered-thread"))]),
            vanish_after_first: true,
            ..Callers::default()
        });
        let cloud = Arc::new(RedeemCloud::default());
        let core = core_with_cloud(home.path(), callers.clone(), cloud.clone());
        let other: Registration = serde_json::from_value(json!({
            "name": "other-agent", "agentID": "a_2",
            "target": {"kind": "codex", "id": "other-thread"},
            "baseURL": "https://cast.test", "registeredAt": "2026-11-01T12:00:00Z"
        }))
        .unwrap();
        core.store
            .update(|store| store.registrations.push(other))
            .unwrap();
        let outbound = crate::relay::outbound::Outbound::new(core, Arc::new(Direct));
        let request = crate::relay::outbound::Request {
            method: "POST".into(),
            path: "/end".into(),
            body: serde_json::to_vec(&json!({"name": "other-agent"})).unwrap(),
            ..Default::default()
        };
        let refused = outbound
            .handle(REGISTERED, crate::relay::peer::current_uid(), &request)
            .await
            .unwrap_err();
        assert_eq!(refused.code, "end_refused");
        assert!(refused.message.contains("owner_approval.approval_ref"));
        assert_eq!(callers.asked.lock().unwrap().len(), 1);
        assert!(cloud.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn socket_end_reports_the_approved_stop_to_the_account() {
        use crate::relay::usage::{UsageOperation, UsageOutcome};

        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers {
            sessions: HashMap::from([(REGISTERED, session("registered-thread"))]),
            ..Callers::default()
        });
        let cloud = Arc::new(RedeemCloud::default());
        *cloud.answer.lock().unwrap() = json!({"ok": true, "consumed": true});
        let account = crate::relay::test_account::TestAccount::new();
        let usage = account.usage.clone();
        let core = core_with_cloud_and_account(
            home.path(),
            callers,
            cloud.clone(),
            Some(account.into_plugin()),
        );
        let other: Registration = serde_json::from_value(json!({
            "name": "other-agent", "agentID": "a_2",
            "target": {"kind": "codex", "id": "other-thread"},
            "baseURL": "https://cast.test", "registeredAt": "2026-11-01T12:00:00Z"
        }))
        .unwrap();
        core.store
            .update(|store| store.registrations.push(other))
            .unwrap();
        let outbound = crate::relay::outbound::Outbound::new(core, Arc::new(Direct));
        let request = crate::relay::outbound::Request {
            method: "POST".into(),
            path: "/end".into(),
            body: serde_json::to_vec(&json!({
                "name": "other-agent",
                "owner_approval": {"approval_ref": "apv_7Q2abcdEF"}
            }))
            .unwrap(),
            ..Default::default()
        };
        let answer = outbound
            .handle(REGISTERED, crate::relay::peer::current_uid(), &request)
            .await;
        assert_eq!(cloud.calls.lock().unwrap().len(), 1);
        let events = usage.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].operation, UsageOperation::AgentUnregister);
        assert_eq!(events[0].outcome, UsageOutcome::Started);
        assert_eq!(events[1].operation, UsageOperation::AgentUnregister);
        assert_eq!(
            events[1].outcome,
            if answer.is_ok() {
                UsageOutcome::Succeeded
            } else {
                UsageOutcome::Failed
            }
        );
    }

    /// The reported Desktop refusal reached the bridge as `agents.end`
    /// from a named Codex session. A verified approval must reach the stop
    /// dispatcher after Cloud redeems the action for the named agent.
    #[tokio::test]
    async fn reported_approved_stop_passes_the_bridge_guard() {
        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers {
            sessions: HashMap::from([(REGISTERED, session("registered-thread"))]),
            ..Callers::default()
        });
        let cloud = Arc::new(RedeemCloud::default());
        let core = core_with_cloud(home.path(), callers, cloud.clone());
        let stopped: Registration = serde_json::from_value(json!({
            "name": "relaycast-search-outage-finn", "agentID": "a_finn",
            "target": {"kind": "codex", "id": "finn-thread"},
            "baseURL": "https://cast.test", "registeredAt": "2026-11-01T12:00:00Z"
        }))
        .unwrap();
        core.store
            .update(|store| {
                store.registrations[0].name = "codex-relayhistory-pipeline-clear-hd".into();
                let token = store.tokens.remove("codex-api").unwrap();
                store
                    .tokens
                    .insert("codex-relayhistory-pipeline-clear-hd".into(), token);
                store.registrations.push(stopped);
            })
            .unwrap();
        let context = from(Some(REGISTERED));
        let name = "relaycast-search-outage-finn";
        let without_approval =
            crate::relay::server::call_from(&core, &context, "agents.end", json!({"name": name}))
                .await
                .unwrap_err();
        assert!(without_approval
            .message
            .contains("owner_approval.approval_ref"));
        assert!(cloud.calls.lock().unwrap().is_empty());

        *cloud.answer.lock().unwrap() = json!({"ok": true, "consumed": true});
        let result = crate::relay::server::call_from(
            &core,
            &context,
            "agents.end",
            json!({"name": name, "owner_approval": {"approval_ref": "apv_7UAbuhWDP4l6WQHsKidZi5"}}),
        )
        .await
        .unwrap_err();
        // This fixture has no owned spawn, so dispatch refuses on that
        // ordinary stop precondition. It has passed the session guard.
        assert!(
            result.message.contains("did not spawn"),
            "{}",
            result.message
        );
        let calls = cloud.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["recipient_agent_id"], "a_1");
        assert_eq!(calls[0]["approval_id"], "apv_7UAbuhWDP4l6WQHsKidZi5");
        assert_eq!(
            calls[0]["action"],
            json!({"class": "destructive", "target": "agents.end:a_finn"})
        );
    }

    #[tokio::test]
    async fn a_caller_with_no_pid_is_served_without_a_walk() {
        let home = tempfile::tempdir().unwrap();
        let callers = Arc::new(Callers::default());
        let core = core(home.path(), callers.clone());
        admit_person_send(&core, &from(None)).await.unwrap();
        admit_person_send(&core, &CallContext::default())
            .await
            .unwrap();
        assert!(callers.asked.lock().unwrap().is_empty());
    }
}
