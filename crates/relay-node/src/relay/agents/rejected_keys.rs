//! A registration's saved workspace key that Relaycast rejects. Each
//! registration keeps the key it registered with, and a rotation is only
//! rewritten into those copies when the core sees both keys verify to one
//! workspace; a key rotated while the core was elsewhere (another sign-in,
//! a rotation whose grace lapsed while it was off) strands them: every
//! removal, presence and marker write fails with 401 on each pass, and the
//! registration can never leave. The core's current key settles it: when
//! that key's workspace holds this very agent (the same Relaycast agent
//! id), the saved key was rotated and every saved copy moves to the current
//! one; when it holds no such agent, the rejected key's workspace is out of
//! this computer's reach, and nothing it would write there can land.

use crate::relay::daemon::Core;
use crate::relay::sdk_gaps;
use crate::relay::state::Level;
use crate::relay::store::Registration;
use crate::relay::workspace::{Secret, Workspace};

/// What the core's current key says of a rejected saved key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyProof {
    /// The current key's workspace holds this exact agent and its key was
    /// saved. A rejected key saved on that subject can migrate its copies;
    /// a legacy subject with no saved key adopts only its own proved key.
    Current {
        key: Secret,
        control_url: Option<String>,
    },
    /// The current key's workspace holds no such agent: the saved key's
    /// workspace cannot be written to from here any more.
    Unreachable,
    /// Nothing is proved: not a rejected credential, no other key at this
    /// origin, or the check itself failed. Try again later.
    Unknown,
}

/// Only a 401 says the key itself is no longer valid; a 403 is a valid key
/// refused one action, which no other key should be tried for.
fn rejects_the_key(error: &relaycast::RelayError) -> bool {
    matches!(error, relaycast::RelayError::Api { status: 401, .. })
}

/// The Relaycast id of the agent `name` in the workspace `key` belongs to,
/// or `None` when that workspace has no agent of the name.
async fn agent_id(current: &Workspace, name: &str) -> relaycast::Result<Option<String>> {
    // `GET /v1/agents/{name}`: brokered by Control for a node credential.
    let workspace = sdk_gaps::workspace_http(current)?;
    let agent = sdk_gaps::get_agent(&workspace, name).await?;
    match agent {
        None => Ok(None),
        // An answer without a readable id proves nothing either way.
        Some(agent) => agent["id"]
            .as_str()
            .map(|id| Some(id.to_owned()))
            .ok_or_else(|| relaycast::RelayError::InvalidResponse("agent without an id".into())),
    }
}

impl Core {
    /// Settles a write `registration` made with its saved key `rejected`
    /// that failed with `error`. Asks once, with the current key, whether
    /// its workspace holds this agent; a rotation found is saved for every
    /// copy of the rejected key, pending cleanups included.
    pub(crate) async fn prove_rejected_key(
        &self,
        registration: &Registration,
        rejected: &Secret,
        error: &relaycast::RelayError,
    ) -> KeyProof {
        if !rejects_the_key(error) {
            return KeyProof::Unknown;
        }
        self.prove_rejected_saved_key(registration, rejected).await
    }

    /// [`Core::prove_rejected_key`] for a caller that already knows
    /// Relaycast rejected `rejected` itself (a 401 mapped to
    /// `ErrorKind::Unauthorized`).
    pub(crate) async fn prove_rejected_saved_key(
        &self,
        registration: &Registration,
        rejected: &Secret,
    ) -> KeyProof {
        let Some(current) = self
            .workspace()
            .filter(|w| w.base_url == registration.base_url && w.key != *rejected)
        else {
            return KeyProof::Unknown;
        };
        let checked = agent_id(&current, &registration.name).await;
        match checked {
            Ok(Some(id)) if id == registration.agent_id => {
                self.adopt_rotation(registration, rejected, current)
            }
            // Another agent holds the name there, or none does.
            Ok(_) => KeyProof::Unreachable,
            Err(_) => KeyProof::Unknown,
        }
    }

    /// Runs `write` with `registration`'s saved `key`, recording the
    /// outcome; when that key is rejected and proved rotated, once more
    /// with the current key. Also says whether the key's workspace is out
    /// of reach, so the caller stops retrying a write that cannot land.
    pub(crate) async fn write_with_saved_key<F, Fut>(
        &self,
        registration: &Registration,
        key: &Secret,
        write: F,
    ) -> (relaycast::Result<()>, bool)
    where
        F: Fn(Secret) -> Fut,
        Fut: std::future::Future<Output = relaycast::Result<()>>,
    {
        let base = &registration.base_url;
        let result = write(key.clone()).await;
        self.observe_relaycast_write_result(&self.relaycast_scope(base, key), &result);
        let Err(error) = &result else {
            return (result, false);
        };
        match self.prove_rejected_key(registration, key, error).await {
            KeyProof::Current { key: current, .. } => {
                let retried = write(current.clone()).await;
                self.observe_relaycast_write_result(
                    &self.relaycast_scope(base, &current),
                    &retried,
                );
                (retried, false)
            }
            KeyProof::Unreachable => (result, true),
            KeyProof::Unknown => (result, false),
        }
    }

    fn adopt_rotation(
        &self,
        registration: &Registration,
        rejected: &Secret,
        current: Workspace,
    ) -> KeyProof {
        let base = registration.base_url.clone();
        let control_url = current.control_url.clone();
        let current = current.key;
        let saved = self.store.update_current(|store| {
            let Some(held) = store.registration_named(&registration.name) else {
                return None;
            };
            // Proof HTTP awaited. Never merge an old whole registration over
            // a current replacement/target/launch/alias merely to rotate keys.
            let same_subject = held.agent_id == registration.agent_id
                && held.target == registration.target
                && held.base_url == registration.base_url
                && held.gate.is_some() == registration.gate.is_some()
                && held
                    .spawn
                    .as_ref()
                    .map(|s| (&s.invocation_id, s.gate_launch))
                    == registration
                        .spawn
                        .as_ref()
                        .map(|s| (&s.invocation_id, s.gate_launch))
                && held.alias.as_ref().map(|a| (&a.name, &a.agent_id))
                    == registration.alias.as_ref().map(|a| (&a.name, &a.agent_id))
                && held
                    .retired()
                    .map(|a| (&a.name, &a.agent_id))
                    .eq(registration.retired().map(|a| (&a.name, &a.agent_id)));
            let known_old = held.workspace_key == registration.workspace_key
                && held.control_url == registration.control_url;
            let already_proved =
                held.workspace_key.as_ref() == Some(&current) && held.control_url == control_url;
            if !same_subject || !(known_old || already_proved) {
                return None;
            }
            let changed = if registration.workspace_key.as_ref() == Some(rejected) {
                // Only a saved rejected key binds the old workspace to this
                // subject's proof. Other saved copies may then migrate too.
                store.rotate_workspace_key(&base, rejected, &current, control_url.as_deref())
            } else if registration.workspace_key.is_none() {
                // Legacy fallback authority was not saved on this subject.
                // Its immutable-agent proof adopts only this exact row; the
                // rejected fallback may belong to another workspace here.
                if already_proved {
                    0
                } else {
                    let mut adopted = held.clone();
                    adopted.workspace_key = Some(current.clone());
                    adopted.control_url = control_url.clone();
                    store.update(adopted);
                    1
                }
            } else {
                // A request made with another key cannot establish that this
                // subject's saved key was the rejected one.
                return None;
            };
            // Current describes this exact saved subject, not merely a
            // successful proof GET or another row's migration count.
            store
                .registration_named(&registration.name)
                .filter(|saved| {
                    saved.workspace_key.as_ref() == Some(&current)
                        && saved.control_url == control_url
                })
                .map(|_| changed)
        });
        match saved {
            // An earlier proof already moved every saved copy: nothing new.
            Ok(Some(0)) => KeyProof::Current {
                key: current,
                control_url,
            },
            Ok(Some(_)) => {
                self.hub.activity(
                    Level::Info,
                    if registration.workspace_key.is_none() {
                        format!(
                            "@{}'s legacy registration now uses the current workspace key that proved this exact agent.",
                            registration.name
                        )
                    } else {
                        format!(
                            "@{}'s saved workspace key was replaced since it registered; this computer's agents in that workspace now use the current one.",
                            registration.name
                        )
                    },
                );
                KeyProof::Current {
                    key: current,
                    control_url,
                }
            }
            Ok(None) => KeyProof::Unknown,
            Err(error) => {
                self.hub.activity(
                    Level::Warning,
                    format!(
                        "@{}'s saved workspace key was replaced, but this computer could not save the current one: {error}",
                        registration.name
                    ),
                );
                KeyProof::Unknown
            }
        }
    }
}

#[cfg(test)]
#[path = "rejected_keys_tests.rs"]
mod tests;
