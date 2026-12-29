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
}

impl Core {
    pub(crate) fn incumbent_admission(
        &self,
        registration: &Registration,
    ) -> Result<Option<File>, ()> {
        admit(self.config.env.get(ENV).map(String::as_str), registration)
    }
}

fn bounded(file: &File) -> Result<Vec<u8>, ()> {
    let mut bytes = Vec::new();
    file.take(8193).read_to_end(&mut bytes).map_err(|_| ())?;
    (bytes.len() <= 8192).then_some(bytes).ok_or(())
}

fn admit(spec: Option<&str>, registration: &Registration) -> Result<Option<File>, ()> {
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
    fs2::FileExt::try_lock_shared(&file).map_err(|_| ())?;
    let state = File::open(path.with_file_name("gate.json")).map_err(|_| ())?;
    let gate: State = serde_json::from_slice(&bounded(&state)?).map_err(|_| ())?;
    if gate.binding_sha256 != digest || gate.generation == 0 || gate.paused {
        return Err(());
    }
    Ok(Some(file))
}
