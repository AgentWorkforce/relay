//! Enrolling the spawn node (`POST /v1/nodes`): a new node, a rotation
//! under the node's own id, the saved node kept under a new workspace key,
//! and an alternate name when another node holds this one.

use super::enrollment::{
    alternate, fingerprint, forget, fresh_id, load, named_for, node_file, pending, pending_file,
    read, save, save_pending, Enrollment, Pending, RenamedFrom,
};
use super::NodeConfig;
use crate::relay::contract::plan::PlanLimitExceeded;
use crate::relay::node_credential;
use crate::relay::sdk_gaps;
use crate::relay::spawn::wire;
use crate::relay::store::random_hex;
use crate::relay::workspace::{is_node_key, workspace_route, Secret};
use relaycast::RequestOptions;
use serde_json::Value;

/// How many other names a node tries when another node holds its own.
pub(super) const ALTERNATES: usize = 3;

/// Why an enrollment failed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refused {
    /// Another node holds the name (`node_name_conflict`), with why the
    /// node did not enroll, naming the name.
    NameTaken(String),
    /// Relaycast has a node under the id asked for a new one: another's
    /// (`node_id_conflict`), or one an earlier attempt enrolled whose
    /// answer with its token was lost (`node_token_proof_required` without
    /// proof). Either way its token is nothing here holds.
    IdTaken,
    /// Relaycast no longer takes the node's token as proof of it
    /// (`node_token_proof_required` with the token sent): a rotation it
    /// refuses the same way every time. A 401 is never that: it is the
    /// workspace key refused (`unauthorized`, `workspace_expired`), which
    /// the node waits out with its enrollment kept.
    ProofRefused(String),
    /// Relaycast refused the rotation's `Idempotency-Key`
    /// (`node_rotation_idempotency_*`): a new key is tried once.
    KeyRefused(String),
    /// Anything else; trying again may succeed.
    Failed(String),
    /// Every name tried was taken: trying again would loop.
    NoName(String),
    /// The plan's device cap is reached.
    PlanLimit(PlanLimitExceeded),
    /// The node credential is bound to another node name (the broker's
    /// `403 node_mismatch`): the node does not start.
    NodeMismatch(String),
    /// Control refused a gate-only desktop's relay-node credential
    /// (`NodeConfig::desktop_credential`, `401`): the node stops and marks
    /// it, so the desktop mints another.
    CredentialRejected,
}

/// Why spawning is unavailable on a gate-only install that has no
/// relay-node credential or no Control URL to reach Control's node bridge
/// with.
pub(crate) const GATE_ONLY_UNAVAILABLE: &str = "Spawning is unavailable on this computer: this Agent Relay install is gate-only and its Control bridge is not available.";

impl Refused {
    pub(super) fn reason(self) -> String {
        match self {
            Refused::IdTaken => {
                "Agent Relay did not enroll this computer: another node holds its id.".into()
            }
            Refused::NameTaken(reason)
            | Refused::ProofRefused(reason)
            | Refused::KeyRefused(reason)
            | Refused::Failed(reason)
            | Refused::NoName(reason)
            | Refused::NodeMismatch(reason) => reason,
            Refused::PlanLimit(limit) => limit.message(),
            Refused::CredentialRejected => super::BRIDGE_CREDENTIAL_REFUSED.into(),
        }
    }
}

/// The client for `config`'s workspace-key calls: Relaycast for a workspace
/// key, the Control broker for a node-scoped one.
#[allow(clippy::result_large_err)] // relaycast::RelayError, like every SDK call here
fn workspace_http(
    config: &NodeConfig,
) -> relaycast::Result<crate::relay::diagnostic_http::HttpClient> {
    sdk_gaps::route_http(&workspace_route(
        &config.base_url,
        &config.workspace_key,
        config.control_url.as_deref(),
    ))
}

/// Why the node does not start when its credential belongs to another node.
/// Names the configured node, never the credential.
fn node_mismatch(config: &NodeConfig, name: &str) -> Refused {
    Refused::NodeMismatch(format!(
        "Agent Relay did not start this computer's spawn node: its node credential is bound to another node name than \"{name}\" (configured node \"{}\"). Use a node credential issued for this node.",
        config.node_name
    ))
}

/// Whether Control refused `config`'s workspace credential, a gate-only
/// desktop's relay-node credential: the broker's `401` (`token_invalid`,
/// revoked or expired; it never passes Relaycast's own 401 through). Only
/// for the desktop's credential, which the desktop can mint again; any
/// other credential's 401 is waited out as before.
fn desktop_credential_refused(config: &NodeConfig, error: &relaycast::RelayError) -> bool {
    config.desktop_credential
        && node_scoped(config)
        && node_credential::rejects(crate::relay::workspace::KeyKind::NodeScoped, error)
}

/// Whether `config`'s workspace credential is node-scoped (`sh_wk_…`): it
/// is bound to the configured node name, so no alternate name is tried.
pub(super) fn node_scoped(config: &NodeConfig) -> bool {
    is_node_key(config.workspace_key.expose())
}

/// Whether `enrollment` can be used under `config`: a bridged one (no token
/// of its own) only where Control's bridge is, a node-scoped credential with
/// a Control origin.
fn bridge_fits(config: &NodeConfig, enrollment: &Enrollment) -> bool {
    !enrollment.bridged || (node_scoped(config) && config.control_url.is_some())
}

/// Why `name` was not enrolled: another node holds it. A node credential is
/// bound to its one name, so the holder is a stale node of the same name
/// that has to be released, or has to expire, before this one enrolls.
/// Under a node credential, also names the node saved under another name
/// (an alternate taken under a workspace key), which is not kept (`saved`).
fn name_taken(config: &NodeConfig, name: &str) -> Refused {
    Refused::NameTaken(if node_scoped(config) {
        let not_kept = read(config)
            .filter(|kept| kept.node_name != config.node_name)
            .map(|kept| saved_name_not_kept(config, &kept.node_name))
            .unwrap_or_default();
        format!(
            "Agent Relay did not enroll this computer: a stale node still holds the name \"{name}\" its node credential is bound to. Release that node in Agent Relay or wait for it to expire; Agent Relay tries again.{not_kept}"
        )
    } else {
        "Agent Relay did not enroll this computer: another node holds its name.".into()
    })
}

/// Why the node saved as `saved` is not kept under a node credential: it
/// was enrolled under another name than the configured one.
fn saved_name_not_kept(config: &NodeConfig, saved: &str) -> String {
    format!(
        " This computer's saved node \"{saved}\" is not kept: it was enrolled under another name, and a node credential is bound to the configured node name \"{}\".",
        config.node_name
    )
}

fn save_failed(error: std::io::Error) -> Refused {
    Refused::Failed(format!(
        "Could not save this computer's spawn node: {error}"
    ))
}

/// `POST /v1/nodes` for `node_id` as `name`; with `rotation`, a rotation
/// proved by the current token and replayed by Relaycast under its key.
/// A new node sends neither: Relaycast refuses an `Idempotency-Key`
/// without the token (`node_rotation_idempotency_requires_current_token`),
/// as it replays only rotations.
pub(super) async fn enroll(
    config: &NodeConfig,
    node_id: &str,
    name: &str,
    rotation: Option<(&Secret, &str)>,
) -> Result<Enrollment, Refused> {
    enroll_as(config, node_id, name, rotation, false).await
}

/// [`enroll`], saving the node as chosen (`Enrollment::chosen`) when
/// `chosen` says so as well as when its name is a chosen one, in the same
/// write as its new token.
async fn enroll_as(
    config: &NodeConfig,
    node_id: &str,
    name: &str,
    rotation: Option<(&Secret, &str)>,
    chosen: bool,
) -> Result<Enrollment, Refused> {
    let http = workspace_http(config).map_err(|error| Refused::Failed(error.to_string()))?;
    let body = wire::enroll_body(node_id, name, &config.version);
    let proof = rotation.is_some();
    let options = rotation.map(|(token, key)| RequestOptions {
        headers: Some(vec![(
            "X-Relaycast-Node-Token".into(),
            token.expose().to_string(),
        )]),
        idempotency_key: Some(key.to_string()),
    });
    let data: Value = http
        .post("/v1/nodes", Some(body), options)
        .await
        .map_err(|error| {
            if let Some(limit) = PlanLimitExceeded::from_relaycast(&error) {
                return Refused::PlanLimit(limit);
            }
            if node_credential::is_node_mismatch(&error) {
                return node_mismatch(config, name);
            }
            if desktop_credential_refused(config, &error) {
                return Refused::CredentialRejected;
            }
            let failed =
                || Refused::Failed(format!("Agent Relay did not enroll this computer: {error}"));
            match error.code() {
                Some("node_name_conflict") => name_taken(config, name),
                // With proof, `node_id_conflict` cannot happen: the id is
                // this node's own, proven. It would fall to `Failed` and
                // the same id be tried again.
                Some("node_id_conflict" | "node_token_proof_required") if !proof => {
                    Refused::IdTaken
                }
                Some("node_token_proof_required") => Refused::ProofRefused(format!(
                    "Agent Relay no longer accepts this computer's node token: {error}"
                )),
                Some(code) if proof && code.starts_with("node_rotation_idempotency") => {
                    Refused::KeyRefused(failed().reason())
                }
                _ => failed(),
            }
        })?;
    let token = data["token"].as_str().filter(|token| !token.is_empty());
    // On a gate-only install Control's broker keeps the node token and
    // answers `{id, name}` alone: the node is bridged through Control.
    // Only a node-scoped credential talks to that broker; a workspace key's
    // answer without a token is refused as before.
    let bridged = token.is_none() && node_scoped(config) && config.control_url.is_some();
    if token.is_none() && !bridged {
        return Err(Refused::Failed(
            "Agent Relay enrolled this computer without a node token.".into(),
        ));
    }
    let enrollment = Enrollment {
        node_id: data["id"].as_str().unwrap_or(node_id).to_string(),
        node_name: name.to_string(),
        token: Secret::new(token.unwrap_or_default().to_string()),
        base_url: config.base_url.clone(),
        workspace: fingerprint(&config.workspace_key),
        rotation_key: None,
        bridged,
        chosen: chosen || chosen_name(config, name),
        renamed_from: None,
    };
    save(&node_file(config), &enrollment).map_err(save_failed)?;
    Ok(enrollment)
}

/// Whether `name` is a chosen one: the one Settings names, or one that is
/// neither the computer's own nor an alternate of it.
fn chosen_name(config: &NodeConfig, name: &str) -> bool {
    config.chosen_name.as_deref() == Some(name) || !named_for(name, &config.node_name)
}

/// Why a chosen name was not taken: another node holds it.
fn chosen_taken(kept: &str, wanted: &str) -> Refused {
    Refused::NameTaken(format!(
        "This computer's spawn node stays \"{kept}\": another node in this workspace holds \"{wanted}\". Release that node in Agent Relay, or choose another name."
    ))
}

/// Why a node-scoped install's spawn node keeps its name.
pub(super) const RENAME_UNAVAILABLE: &str = "This computer's spawn node keeps its name: its node credential is bound to that name, so it cannot be renamed here.";

/// The name `current` should go by now, when that is not its own: the one
/// chosen in Settings, or the computer's own once a chosen name is cleared.
pub(super) fn wanted_name(config: &NodeConfig, current: &Enrollment) -> Option<String> {
    match (&config.chosen_name, current.chosen) {
        (Some(chosen), _) if *chosen != current.node_name => Some(chosen.clone()),
        (None, true) => Some(config.node_name.clone()),
        _ => None,
    }
}

/// Renames `current` to `name` under its own id: a rotation proved by its
/// token, so its claim and spawned agents stay with it. Like any rotation,
/// the new name and key are saved before the request, so one whose answer
/// is lost is replayed as sent (`rotate`) before the node next registers.
/// A name chosen in Settings takes no alternate: another node holding it
/// is `NameTaken`, and the node keeps its name. Going back to the
/// computer's own name may take an alternate of it, as enrolling does.
/// Any definite refusal puts `current` back as it was.
pub(super) async fn rename(
    config: &NodeConfig,
    current: &Enrollment,
    name: &str,
) -> Result<Enrollment, Refused> {
    let path = node_file(config);
    let alternates = config.chosen_name.is_none();
    let mut target = name.to_string();
    let mut names = 0;
    let mut rekeyed = false;
    loop {
        let key = random_hex(48);
        let chosen = chosen_name(config, &target);
        let pending = Enrollment {
            node_name: target.clone(),
            rotation_key: Some(key.clone()),
            chosen,
            renamed_from: Some(RenamedFrom {
                name: current.node_name.clone(),
                chosen: current.chosen,
            }),
            ..current.clone()
        };
        save(&path, &pending).map_err(save_failed)?;
        match enroll_as(
            config,
            &pending.node_id,
            &target,
            Some((&pending.token, &key)),
            chosen,
        )
        .await
        {
            Ok(renamed) => return Ok(renamed),
            Err(Refused::NameTaken(_)) if alternates && names < ALTERNATES => {
                names += 1;
                target = alternate(&config.node_name);
            }
            Err(Refused::KeyRefused(_)) if !rekeyed => rekeyed = true,
            // Not known either way: kept, to be replayed.
            Err(failed @ Refused::Failed(_)) => return Err(failed),
            Err(refused) => {
                save(&path, current).map_err(save_failed)?;
                return Err(match refused {
                    Refused::NameTaken(_) if !alternates => {
                        chosen_taken(&current.node_name, &target)
                    }
                    Refused::NameTaken(_) => no_name(config),
                    refused => refused,
                });
            }
        }
    }
}

/// Replays `pending`'s rename, whose answer was lost, as it was sent: the
/// same name under the same key, so Relaycast answers it as it did (or
/// carries it out now). Never an alternate, whatever the name: a name
/// another node holds, or any other definite refusal, puts the node back
/// under the name it had (`Enrollment::before_rename`), and the caller
/// says why. No answer leaves it to be replayed again. A key Relaycast
/// refuses is replaced once, as for any rotation.
pub(super) async fn replay_rename(
    config: &NodeConfig,
    pending: &Enrollment,
) -> Result<Enrollment, Refused> {
    let Some(mut key) = pending.rotation_key.clone() else {
        return Ok(pending.clone());
    };
    let path = node_file(config);
    let mut sent = pending.clone();
    let mut rekeyed = false;
    loop {
        match enroll_as(
            config,
            &sent.node_id,
            &sent.node_name,
            Some((&sent.token, &key)),
            pending.chosen,
        )
        .await
        {
            Ok(renamed) => return Ok(renamed),
            Err(Refused::KeyRefused(_)) if !rekeyed => {
                rekeyed = true;
                key = random_hex(48);
                sent.rotation_key = Some(key.clone());
                save(&path, &sent).map_err(save_failed)?;
            }
            Err(failed @ Refused::Failed(_)) => return Err(failed),
            Err(refused) => {
                let previous = pending.before_rename();
                save(&path, &previous).map_err(save_failed)?;
                return Err(match refused {
                    Refused::NameTaken(_) => chosen_taken(&previous.node_name, &pending.node_name),
                    refused => refused,
                });
            }
        }
    }
}

fn no_name(config: &NodeConfig) -> Refused {
    Refused::NoName(format!(
        "Agent Relay did not enroll this computer: other nodes in this workspace already use \"{}\" and every other name tried for it. Turn Accept spawns from Agent Relay off and on to try again.",
        config.node_name
    ))
}

/// Enrolls a new node (`current` none) or rotates `current`, under its
/// name, or under an alternate of the configured name when another node
/// holds it. A new node then takes `<name>-<4 hex>`: it can be another
/// computer of the same name in this workspace, or this computer's own node
/// from an install whose `spawn-node.json` is gone, whose token nothing here
/// holds to prove it. A rotation's node is renamed under its own id, so its
/// agents stay bound to it: the name is held by another node only when
/// Relaycast no longer has this one under it. The name is saved with the
/// node, so every restart reuses it. When every name tried is taken, the
/// node says so rather than trying again. A node credential (`sh_wk_…`) is
/// bound to the configured name, which Control's broker holds it to: it
/// never takes an alternate, and a name another node holds is `NameTaken`.
pub(super) async fn enroll_named(
    config: &NodeConfig,
    current: Option<&Enrollment>,
) -> Result<Enrollment, Refused> {
    match current {
        Some(current) => rotate_named(config, current).await,
        None => enroll_new(config).await,
    }
}

/// A new node, asked for as the `Pending` one saved before its first
/// `POST /v1/nodes`: the same id on every attempt of the series, and the
/// name saved is the last one not refused, so a name another node holds is
/// never asked for again after a failure on its alternate; an alternate is
/// taken only after `NameTaken`, `ALTERNATES` of them in a series, counted
/// in the record so a restart does not start the count over. An id
/// Relaycast has a node under
/// (`IdTaken`) is replaced by a fresh one under the same name: Relaycast
/// replays no first enrollment, so one it completed whose answer was lost
/// is met that way on the next attempt, and the node left behind, holding
/// the name, is offline by construction. With Relaycast's replacement of
/// an offline holder (relaycast-cloud, behind a flag) the same name then
/// succeeds; without it the next answer is `NameTaken` and the alternate
/// follows, one request later and no alternate burned needlessly. Either
/// way the node left behind stays offline and harmless.
async fn enroll_new(config: &NodeConfig) -> Result<Enrollment, Refused> {
    let path = pending_file(config);
    let mut pending = match pending(config) {
        Some(pending) => pending,
        None => {
            let pending = Pending::new(config, &config.node_name);
            save_pending(&path, &pending).map_err(save_failed)?;
            pending
        }
    };
    let mut ids = 0;
    let alternates = !node_scoped(config);
    loop {
        match enroll(config, &pending.node_id, &pending.node_name, None).await {
            Err(Refused::NameTaken(_)) if alternates && pending.alternates < ALTERNATES => {
                pending.alternates += 1;
                pending.node_name = alternate(&config.node_name);
            }
            // A node credential is bound to its name: no alternate. The
            // pending node is kept, to ask for the same name again.
            Err(taken @ Refused::NameTaken(_)) if !alternates => return Err(taken),
            Err(Refused::NameTaken(_)) => {
                // Nothing enrolled to keep: the next start asks for a new
                // node.
                let _ = forget(&path);
                return Err(no_name(config));
            }
            Err(Refused::IdTaken) if ids < ALTERNATES => {
                ids += 1;
                pending.node_id = fresh_id();
            }
            Err(refused @ Refused::IdTaken) => return Err(Refused::Failed(refused.reason())),
            Ok(enrolled) => {
                let _ = forget(&path);
                return Ok(enrolled);
            }
            done => return done,
        }
        save_pending(&path, &pending).map_err(save_failed)?;
    }
}

/// A rotation of `current` under its own id (`enroll_named`). Its key is
/// kept until a rotation succeeds, so one whose answer was lost is replayed
/// rather than refused; one Relaycast refuses as a key is replaced once.
async fn rotate_named(config: &NodeConfig, current: &Enrollment) -> Result<Enrollment, Refused> {
    // A bridged node holds no token to prove itself with: Control sends the
    // one it keeps, so it is enrolled again under its own id and name.
    if current.bridged {
        return enroll(config, &current.node_id, &current.node_name, None).await;
    }
    let path = node_file(config);
    let mut pending = current.clone();
    let mut key = match pending.rotation_key.clone() {
        Some(key) => key,
        None => {
            let key = random_hex(48);
            pending.rotation_key = Some(key.clone());
            save(&path, &pending).map_err(save_failed)?;
            key
        }
    };
    let mut names = 0;
    let mut rekeyed = false;
    let alternates = !node_scoped(config);
    loop {
        match enroll_as(
            config,
            &pending.node_id,
            &pending.node_name,
            Some((&pending.token, &key)),
            // A rotation under the same name keeps it chosen.
            current.chosen && pending.node_name == current.node_name,
        )
        .await
        {
            Err(Refused::NameTaken(_)) if alternates && names < ALTERNATES => {
                // Another body: a new key, so Relaycast does not take it
                // for a replay of the refused one. Saved first with the
                // name, so one whose answer is lost is replayed as sent.
                names += 1;
                pending.node_name = alternate(&config.node_name);
            }
            // A node credential is bound to its name: no alternate.
            Err(taken @ Refused::NameTaken(_)) if !alternates => return Err(taken),
            Err(Refused::NameTaken(_)) => return Err(no_name(config)),
            Err(Refused::KeyRefused(_)) if !rekeyed => rekeyed = true,
            Err(Refused::KeyRefused(reason)) => return Err(Refused::Failed(reason)),
            done => return done,
        }
        key = random_hex(48);
        pending.rotation_key = Some(key.clone());
        save(&path, &pending).map_err(save_failed)?;
    }
}

/// This workspace's saved node, under its name or the alternate it took.
/// One enrolled with another workspace key is still this workspace's when
/// Relaycast lists its id under its name here:
/// a new key for the same workspace (signing in again) keeps the node,
/// whose name no new node could take while it stays enrolled. `None` when
/// there is no such node, so a new one is enrolled.
/// Under a node credential, a node saved under another name than the
/// configured one is never adopted (`None`), and the broker's
/// `node_mismatch` is `Refused::NodeMismatch`; any other failure is
/// `Refused::Failed`.
pub(super) async fn saved(config: &NodeConfig) -> Result<Option<Enrollment>, Refused> {
    if let Some(enrollment) = load(config).filter(|e| bridge_fits(config, e)) {
        return Ok(Some(enrollment));
    }
    let Some(kept) = read(config) else {
        return Ok(None);
    };
    // A bridged node holds no token: only Control's bridge opens its socket.
    // Without that bridge (a workspace key now, or no Control origin) it is
    // not this computer's node, and a new one is enrolled; its empty token
    // is never sent anywhere.
    if !bridge_fits(config, &kept) {
        return Ok(None);
    }
    // A node credential is bound to the configured name, and Control's
    // broker refuses any other as `node_mismatch`. A node saved under an
    // alternate (taken under a workspace key) is therefore not adopted: a
    // new node is enrolled under the configured name, and a stale holder of
    // that name is reported as one, naming the saved node (`name_taken`).
    if node_scoped(config) && kept.node_name != config.node_name {
        return Ok(None);
    }
    let http = workspace_http(config).map_err(|error| Refused::Failed(error.to_string()))?;
    let holder = sdk_gaps::node_id_named(&http, &kept.node_name)
        .await
        .map_err(|error| {
            // The broker's `403 node_mismatch`: the credential is bound to
            // another name. Kept as such, so the node stops (`connect_once`).
            if node_credential::is_node_mismatch(&error) {
                return node_mismatch(config, &kept.node_name);
            }
            if desktop_credential_refused(config, &error) {
                return Refused::CredentialRejected;
            }
            Refused::Failed(format!(
                "Agent Relay did not say which node is this computer's: {error}"
            ))
        })?;
    // A rename not known to have happened may not have reached Relaycast:
    // the node can still be listed under the name it had. It is kept with
    // the rename still pending, which is replayed under its key before the
    // node registers (`replay_rename`): the request may yet commit, and only
    // its replay recovers the token it would give.
    let kept = if holder.as_deref() == Some(kept.node_id.as_str()) {
        kept
    } else {
        let Some(from) = kept.renamed_from.clone() else {
            return Ok(None);
        };
        // The previous name, then the new one again: a rename that commits
        // between the two lookups is then seen under one of them.
        let mut found = false;
        for name in [from.name.as_str(), kept.node_name.as_str()] {
            let holder = sdk_gaps::node_id_named(&http, name)
                .await
                .map_err(|error| {
                    Refused::Failed(format!(
                        "Agent Relay did not say which node is this computer's: {error}"
                    ))
                })?;
            if holder.as_deref() == Some(kept.node_id.as_str()) {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(None);
        }
        kept
    };
    let adopted = Enrollment {
        workspace: fingerprint(&config.workspace_key),
        ..kept
    };
    save(&node_file(config), &adopted).map_err(save_failed)?;
    Ok(Some(adopted))
}

/// A token Relaycast stopped accepting: rotated with the current one as
/// proof, under the node's own id. The node is not given up here, as its
/// spawned agents are bound to it: a node Relaycast no longer has is
/// enrolled again under the same id (renamed when another node took its
/// name meanwhile, `enroll_named`), and no answer leaves the enrollment to
/// try again after the backoff. A proof Relaycast no longer takes
/// (`Refused::ProofRefused`) is for the caller to count: it is refused the
/// same way every time.
pub(super) async fn rotate(
    config: &NodeConfig,
    enrollment: &Enrollment,
) -> Result<Enrollment, Refused> {
    enroll_named(config, Some(enrollment)).await
}
