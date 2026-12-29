//! Independently buildable example. Foo's backend is an in-memory mailbox.
//! A real provider substitutes its own SDK and validates session ownership.
use agent_relay_node::relay::{
    harness::{
        extension::Extension, messaging::*, sessions::SessionFacet, Descriptor, HarnessAdapter,
        HarnessContext, HarnessId, Installed, SpawnFacet,
    },
    inject::InjectOutcome,
    local::{LocalInjector, LocalSessions},
    session_status::{Requests, SessionWorkSource, SessionWorkState, WorkObservation},
    sessions::DiscoveredSession,
    spawn::{
        launch::{Launch, LaunchError, Launched, SpawnedProcess, Started, TaskHandoff},
        lifecycle::Observation,
        observe::Watched,
    },
    state::{ProcessLiveness, WorkState},
    store::Target,
};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

pub const FOO: Extension = Extension::new("foo", "Foo", build, &FooSessions);
fn id() -> HarnessId {
    HarnessId::from_name("foo").expect("install Foo first")
}
fn build(_: &HarnessContext, descriptor: &'static Descriptor) -> Arc<dyn HarnessAdapter> {
    Arc::new(Foo(descriptor))
}
struct Foo(&'static Descriptor);
#[derive(Default)]
struct Mailbox {
    messages: Vec<String>,
    pending: Requests,
}
static SESSIONS: LazyLock<Mutex<HashMap<Target, Mailbox>>> = LazyLock::new(Default::default);

pub fn messages(target: &Target) -> Vec<String> {
    SESSIONS.lock().unwrap()[target].messages.clone()
}
/// Simulates an incoming event from the Foo SDK.
pub fn update_pending(target: &Target, pending: Requests) {
    SESSIONS.lock().unwrap().get_mut(target).unwrap().pending = pending;
}

impl HarnessAdapter for Foo {
    fn descriptor(&self) -> &'static Descriptor {
        self.0
    }
    fn detect(&self) -> Installed {
        Installed::Yes
    }
    fn spawn(&self) -> Option<&dyn SpawnFacet> {
        Some(self)
    }
}
impl SpawnFacet for Foo {
    fn owns(&self, target: &Target) -> bool {
        id().native_id(target).is_some()
    }
    fn launch(&self, launch: &Launch, started: Started) -> Result<Launched, LaunchError> {
        let target = id()
            .target(&launch.session_id)
            .ok_or_else(|| LaunchError::Failed("invalid Foo id".into()))?;
        {
            let mut sessions = SESSIONS.lock().unwrap();
            if sessions.contains_key(&target) {
                return Err(LaunchError::Failed("already running".into()));
            }
            sessions.insert(
                target.clone(),
                Mailbox {
                    messages: vec![launch.text.clone()],
                    ..Default::default()
                },
            );
        }
        started(&target, None);
        Ok(Launched {
            target,
            process: None,
            task: TaskHandoff::Confirmed,
        })
    }
    fn alive(&self, target: &Target, _: Option<&SpawnedProcess>) -> bool {
        SESSIONS.lock().unwrap().contains_key(target)
    }
    fn stop(&self, target: &Target, _: Option<&SpawnedProcess>) {
        SESSIONS.lock().unwrap().remove(target);
    }
    fn observe(&self, agents: &[Watched]) -> Vec<Observation> {
        agents
            .iter()
            .map(|a| Observation {
                process: if self.alive(&a.target, None) {
                    ProcessLiveness::Running
                } else {
                    ProcessLiveness::Exited
                },
                work: WorkState::Idle,
                turn_in_progress: false,
            })
            .collect()
    }
}

struct FooSessions;
impl SessionFacet for FooSessions {
    fn discover(&self, _: &LocalSessions) -> Option<Vec<DiscoveredSession>> {
        Some(
            SESSIONS
                .lock()
                .unwrap()
                .keys()
                .map(|target| DiscoveredSession {
                    target: target.clone(),
                    title: "Foo workspace".into(),
                    directory: None,
                    updated_at_ms: None,
                    live: true,
                    host: Some("foo".into()),
                    holder: None,
                })
                .collect(),
        )
    }
    fn work(&self, _: &LocalSessions, targets: &[&Target]) -> HashMap<Target, WorkObservation> {
        let sessions = SESSIONS.lock().unwrap();
        targets
            .iter()
            .copied()
            .filter(|t| sessions.contains_key(*t))
            .map(|t| {
                (
                    t.clone(),
                    WorkObservation {
                        state: SessionWorkState::Idle,
                        source: SessionWorkSource::Harness,
                    },
                )
            })
            .collect()
    }
    fn pending(&self, target: &Target) -> Requests {
        SESSIONS
            .lock()
            .unwrap()
            .get(target)
            .map(|s| s.pending)
            .unwrap_or_default()
    }
    fn messaging(&self, _: Arc<LocalInjector>) -> MessagingRegistry {
        MessagingRegistry::new().with_harness(FooMessages)
    }
}

struct FooMessages;
impl MessagingHarness for FooMessages {
    fn runtime_id(&self) -> &'static str {
        "foo"
    }
    fn matches(&self, target: &Target) -> bool {
        id().native_id(target).is_some()
    }
    fn capabilities(&self, _: &Target) -> MessagingCapabilities {
        MessagingCapabilities {
            wake: DeliverySupport::peer_framed("Foo mailbox"),
            ..MessagingCapabilities::all_unsupported("Foo has only a peer mailbox")
        }
    }
    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        if payload.is_native() || framing == FramingPolicy::NonPeerOnly {
            return InjectOutcome::Refused("no native input".into());
        }
        let mut sessions = SESSIONS.lock().unwrap();
        let Some(mailbox) = sessions.get_mut(target) else {
            return InjectOutcome::Refused("ended".into());
        };
        mailbox.messages.push(payload.text.clone());
        InjectOutcome::Delivered
    }
}
