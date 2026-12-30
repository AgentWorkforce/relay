//! Optional, host-local handoff interlock. The two daemons on a host share
//! one operator-owned binding inode. Only the adjacent state file rotates.
//! A permit lives through settlement, not just the admission check.

use super::daemon::Core;
use super::store::{Registration, Target};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

// A socket request may launch a roster read or blocking Cloud operation
// that outlives it. Capture a clone before spawning, so cancellation cannot
// release the lock while that work is still queued or running.
pub(crate) type Permit = Option<Arc<File>>;
tokio::task_local! {
    static REQUEST: std::cell::OnceCell<Arc<File>>;
}

pub(crate) async fn socket_request<T>(operation: impl std::future::Future<Output = T>) -> T {
    with_permit(None, operation).await
}

pub(crate) async fn with_permit<T>(
    permit: Permit,
    operation: impl std::future::Future<Output = T>,
) -> T {
    let slot = std::cell::OnceCell::new();
    if let Some(file) = permit {
        let _ = slot.set(file);
    }
    REQUEST.scope(slot, operation).await
}

/// Tokio tasks do not inherit task-local permits. Clone before spawning.
pub(crate) fn spawn_admitted(operation: impl std::future::Future<Output = ()> + Send + 'static) {
    tokio::spawn(with_permit(retained_permit(), operation));
}

pub(crate) fn retained_permit() -> Permit {
    REQUEST.try_with(|slot| slot.get().cloned()).ok().flatten()
}

const ENV: &str = "AGENT_RELAY_INCUMBENT_FENCE";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    name: String,
    target: Target,
    routes: [Route; 2],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    agent_id: String,
    base_url: String,
    registered_at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    binding_sha256: String,
    generation: u64,
    paused: bool,
    #[serde(default)]
    draining: bool,
}

impl Core {
    pub(crate) fn incumbent_admission(&self, registration: &Registration) -> Result<Permit, ()> {
        admit(
            self.config.env.get(ENV).map(String::as_str),
            &registration.target,
            Some(registration),
        )
    }

    /// Protect a hook or a self-service operation even if its registration
    /// disappeared while the native session was still live.
    pub(crate) fn incumbent_target_admission(&self, target: &Target) -> Result<Permit, ()> {
        let Some(spec) = self.config.env.get(ENV) else {
            return Ok(None);
        };
        let current = self.store.read(|s| s.registration_for(target).cloned());
        admit(Some(spec), target, current.as_ref())
    }
}

fn bounded(file: &File) -> Result<Vec<u8>, ()> {
    let mut bytes = Vec::new();
    file.take(8193).read_to_end(&mut bytes).map_err(|_| ())?;
    (bytes.len() <= 8192).then_some(bytes).ok_or(())
}

fn admit(
    spec: Option<&str>,
    target: &Target,
    registration: Option<&Registration>,
) -> Result<Permit, ()> {
    let Some(spec) = spec else {
        return Ok(None);
    };
    let (digest, path) = spec.split_once(':').ok_or(())?;
    let path = Path::new(path);
    if !path.is_absolute() || path.file_name() != Some("binding.json".as_ref()) {
        return Err(());
    }
    let file = File::open(path).map_err(|_| ())?;
    let bytes = bounded(&file)?;
    if format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err(());
    }
    let binding: Binding = serde_json::from_slice(&bytes).map_err(|_| ())?;
    let [a, b] = &binding.routes;
    if binding.name.trim().is_empty()
        || !binding.target.is_valid()
        || (a.agent_id == b.agent_id && a.base_url == b.base_url)
        || binding.routes.iter().any(|r| {
            r.agent_id.trim().is_empty()
                || r.base_url.trim().is_empty()
                || r.registered_at.trim().is_empty()
        })
    {
        return Err(());
    }
    let Some(registration) = registration else {
        return if target == &binding.target {
            Err(())
        } else {
            Ok(None)
        };
    };
    // Match broadly, reopen narrowly. Rename, rotation and target drift
    // must never turn a covered registration into an unguarded writer.
    if !registration.answers_to(&binding.name)
        && registration.target != binding.target
        && !binding
            .routes
            .iter()
            .any(|r| registration.agent_ids().contains(&r.agent_id))
    {
        return Ok(None);
    }
    if registration.alias.is_some()
        || registration.name != binding.name
        || registration.target != binding.target
        || !binding.routes.iter().any(|r| {
            r.agent_id == registration.agent_id
                && r.base_url == registration.base_url
                && r.registered_at == registration.registered_at
        })
    {
        return Err(());
    }
    let open_generation = || {
        let state = File::open(path.with_file_name("gate.json")).map_err(|_| ())?;
        let gate: State = serde_json::from_slice(&bounded(&state)?).map_err(|_| ())?;
        if gate.binding_sha256 != digest || gate.generation == 0 || gate.paused || gate.draining {
            return Err(());
        }
        Ok(gate.generation)
    };
    // Avoid even transient new readers once drain begins. Recheck under
    // the lock to reject a racing pause or a complete pause/resume cycle.
    let generation = open_generation()?;
    fs2::FileExt::try_lock_shared(&file).map_err(|_| ())?;
    if open_generation()? != generation {
        return Err(());
    }
    let file = Arc::new(file);
    let _ = REQUEST.try_with(|slot| {
        slot.get_or_init(|| file.clone());
    });
    Ok(Some(file))
}

#[cfg(test)]
pub(crate) fn test_gate(
    config: &mut super::daemon::Config,
    registration: &Registration,
) -> impl Fn(bool, u64) + use<> {
    use serde_json::json;
    let path = config.home.join("binding.json");
    let bytes = json!({
        "name":registration.name, "target":registration.target,
        "routes":[
            {"agent_id":registration.agent_id,"base_url":registration.base_url,"registered_at":registration.registered_at},
            {"agent_id":"other","base_url":"https://other.invalid","registered_at":registration.registered_at}
        ]
    }).to_string();
    std::fs::write(&path, &bytes).unwrap();
    let digest = format!("{:x}", Sha256::digest(bytes.as_bytes()));
    config
        .env
        .insert(ENV.into(), format!("{digest}:{}", path.display()));
    move |paused, generation| {
        let state = json!({"binding_sha256": digest, "paused":paused, "generation":generation});
        std::fs::write(path.with_file_name("gate.json"), state.to_string()).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn detached_filing_and_cleanup_keep_the_admission_alive() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let file = File::open(temp.path()).unwrap();
        fs2::FileExt::try_lock_shared(&file).unwrap();
        let (done, finished) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        with_permit(Some(Arc::new(file)), async move {
            spawn_admitted(async move {
                spawn_admitted(async move {
                    let _ = resume.await;
                    done.send(retained_permit().is_some()).unwrap();
                });
            });
        })
        .await;
        assert!(fs2::FileExt::try_lock_exclusive(temp.as_file()).is_err());
        release.send(()).unwrap();
        assert!(finished.await.unwrap());
        fs2::FileExt::try_lock_exclusive(temp.as_file()).unwrap();
    }
}
