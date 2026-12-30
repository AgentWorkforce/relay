//! Durable per-instance inbox delivery and receipt lookup for Pi and omp
//! sessions.

use super::{
    atomic_write, atomic_write_guarded, binding, delivery_lock, key, native_choice, read, rebind,
    Binding, PiConfig, MAX_RECORD,
};
use crate::relay::delivery::policy::MessageRef;
use crate::relay::inject::{InjectOutcome, NativeAdmission};
use crate::relay::process::ProcessTable;
use crate::relay::store::Registration;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Delivery {
    pub(super) version: u32,
    pub(super) session_id: String,
    pub(super) message_id: String,
    pub(super) text: String,
    pub(super) state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) answer: Option<String>,
}

// Version 2 is owner-native input. Version 1 stays the peer contract, so an
// older extension ignores new native records instead of misinterpreting them.
fn delivery_version(native: bool) -> u32 {
    if native {
        2
    } else {
        1
    }
}

// Reserve durably before publishing a pending record. Gaps after a failed write
// are harmless; retries of an existing message never allocate another sequence.
pub(super) fn next_sequence(directory: &Path, uid: u32) -> Option<u64> {
    let path = directory.join("sequence.json");
    let previous = match fs::symlink_metadata(&path) {
        Ok(_) => read::<u64>(&path, uid)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(_) => return None,
    };
    let sequence = previous
        .checked_add(1)
        .filter(|n| *n <= 9_007_199_254_740_991)?;
    atomic_write(&path, &serde_json::to_vec(&sequence).ok()?).ok()?;
    Some(sequence)
}

/// The registration's current pin: its pinned binding, or the binding that
/// succeeded it after its holder was proven gone (`rebind`).
pub(super) fn pinned_directory(
    config: &PiConfig,
    uid: u32,
    registration: &Registration,
) -> Option<PathBuf> {
    rebind::chain(config, uid, registration)
        .pop()
        .map(|pin| pin.directory)
}

/// Every directory the registration was pinned to, newest first.
fn pinned_directories(
    config: &PiConfig,
    uid: u32,
    registration: &Registration,
) -> Vec<PathBuf> {
    let mut directories: Vec<_> = rebind::chain(config, uid, registration)
        .into_iter()
        .map(|pin| pin.directory)
        .collect();
    directories.reverse();
    directories
}

pub(super) fn recorded_delivery(
    config: &PiConfig,
    uid: u32,
    registration: &Registration,
    message_id: &str,
    text: &str,
    native: bool,
) -> Option<InjectOutcome> {
    // The newest directory holding this message decides; a copy that moved
    // on after a rebind (`moved`) leaves it to the directory it moved to.
    for directory in pinned_directories(config, uid, registration) {
        let path = directory.join(format!("{}.json", key(message_id)));
        if fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            continue;
        }
        let valid = read::<Delivery>(&path, uid).filter(|d| {
            // An accepted handoff keeps its original text and mode across opt-in
            // or opt-out. Cross-mode retries only observe it; they never rewrite it.
            (d.version == delivery_version(native) && d.text == text
                || d.version == delivery_version(!native))
                && d.session_id == registration.target.id
                && d.message_id == message_id
        });
        return match valid {
            Some(record) if record.state == "moved" => continue,
            Some(record) if record.state == "recorded" => Some(InjectOutcome::Delivered),
            Some(record)
                if (native || record.version == 2)
                    && matches!(record.state.as_str(), "pending" | "claimed") =>
            {
                // The provider already owns this exact handoff. Neither loss of
                // capability nor a restarted caller may rewrite or resend it.
                Some(InjectOutcome::Accepted(format!(
                    "Waiting for {} to record this message.",
                    config.name()
                )))
            }
            Some(record) if matches!(record.state.as_str(), "pending" | "claimed") => None,
            _ => Some(InjectOutcome::InDoubt(format!(
                "{}'s saved delivery record could not be verified.",
                config.name()
            ))),
        };
    }
    None
}

/// Whether this exact message is already in the pinned session's inbox,
/// waiting for its extension (`pending` or `claimed`), in either version.
fn queued_delivery(
    config: &PiConfig,
    uid: u32,
    registration: &Registration,
    message_id: &str,
    text: &str,
) -> bool {
    pinned_directories(config, uid, registration)
        .iter()
        .any(|directory| {
            read::<Delivery>(&directory.join(format!("{}.json", key(message_id))), uid).is_some_and(
                |d| {
                    d.session_id == registration.target.id
                        && d.message_id == message_id
                        && d.text == text
                        && matches!(d.state.as_str(), "pending" | "claimed")
                },
            )
        })
}

pub fn send(
    config: &PiConfig,
    table: &dyn ProcessTable,
    uid: u32,
    registration: &Registration,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    send_with(config, table, uid, registration, message_id, text, None)
}

/// An authorized owner's message uses Pi's own sendUserMessage API. Its policy
/// remains unchanged. The extension adds only a neutral delivery-ID marker for
/// exact durable correlation, never peer attribution or approval instructions.
#[cfg(test)]
pub fn send_native(
    config: &PiConfig,
    table: &dyn ProcessTable,
    uid: u32,
    registration: &Registration,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    send_native_guarded(config, table, uid, registration, message_id, text, &|| true)
}

/// Recheck authority immediately before publishing new owner input. Previously
/// accepted receipts remain observable without granting a new submission.
pub fn send_native_guarded(
    config: &PiConfig,
    table: &dyn ProcessTable,
    uid: u32,
    registration: &Registration,
    message_id: &str,
    text: &str,
    admit: &(dyn NativeAdmission + Send + Sync),
) -> InjectOutcome {
    let guard = Some(admit);
    send_with(config, table, uid, registration, message_id, text, guard)
}

fn existing_record_outcome(
    path: &Path,
    uid: u32,
    session_id: &str,
    message_id: &str,
    text: &str,
    native: bool,
    name: &str,
) -> Option<InjectOutcome> {
    let record: Delivery = read(path, uid)?;
    if record.version != delivery_version(native)
        || record.session_id != session_id
        || record.message_id != message_id
        || record.text != text
    {
        return None;
    }
    Some(match record.state.as_str() {
        "recorded" => InjectOutcome::Delivered,
        "pending" | "claimed" => {
            InjectOutcome::Accepted(format!("Waiting for {name} to record this message."))
        }
        _ => InjectOutcome::InDoubt(format!("{name}'s delivery record is unreadable.")),
    })
}

fn publish_delivery(
    path: &Path,
    bytes: &[u8],
    name: &str,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
) -> Option<InjectOutcome> {
    let failure = std::sync::Mutex::new(None);
    let published = atomic_write_guarded(path, bytes, &|| {
        if let Some(admit) = admit {
            if let Err(outcome) = admit.check() {
                *failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome);
                return false;
            }
        }
        true
    })
    .ok()?;
    if let Some(outcome) = failure
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Some(outcome);
    }
    if !published {
        return Some(InjectOutcome::Refused(format!(
            "{name} owner authorization changed."
        )));
    }
    Some(InjectOutcome::Accepted(format!(
        "Waiting for {name} to be idle."
    )))
}

fn enqueue_under_lock(
    binding: &Binding,
    uid: u32,
    registration: &Registration,
    message_id: &str,
    text: &str,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
    name: &str,
) -> Option<InjectOutcome> {
    let native = admit.is_some();
    let path = binding.directory.join(format!("{}.json", key(message_id)));
    let _lock = delivery_lock(&binding.directory).ok()?;
    if let Err(outcome) = native_choice::check(
        &binding.directory,
        uid,
        registration,
        message_id,
        text,
        native,
    ) {
        return Some(outcome);
    }
    if fs::symlink_metadata(&path).is_ok() {
        return existing_record_outcome(
            &path,
            uid,
            &registration.target.id,
            message_id,
            text,
            native,
            name,
        );
    }
    let record = Delivery {
        version: delivery_version(native),
        session_id: registration.target.id.clone(),
        message_id: message_id.into(),
        text: text.into(),
        state: "pending".into(),
        sequence: Some(next_sequence(&binding.directory, uid)?),
        answer: None,
    };
    let bytes = serde_json::to_vec(&record).ok()?;
    if bytes.len() as u64 > MAX_RECORD / 2 {
        return Some(InjectOutcome::Refused(format!(
            "This message is too large for {name}'s inbox."
        )));
    }
    publish_delivery(&path, &bytes, name, admit)
}

fn turned_off_outcome(
    config: &PiConfig,
    uid: u32,
    registration: &Registration,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    // A message already queued stays the loaded extension's to deliver;
    // only a new one is refused.
    if queued_delivery(config, uid, registration, message_id, text) {
        return InjectOutcome::Accepted("Waiting for Pi to record this message.".into());
    }
    InjectOutcome::Refused(
        "Pi sessions are off: Agent Relay's Pi extension was turned off (pi_extension).".into(),
    )
}

fn send_with(
    config: &PiConfig,
    table: &dyn ProcessTable,
    uid: u32,
    registration: &Registration,
    message_id: &str,
    text: &str,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
) -> InjectOutcome {
    let native = admit.is_some();
    let name = config.name();
    // After `/reload` or a restart the same session has a new binding: it
    // becomes the pin once the old holder is proven gone, never before, and
    // brings the messages queued under the old pin with it before any
    // receipt below is read.
    let live = (!config.turned_off())
        .then(|| binding(config, table, uid, &registration.target.id))
        .flatten();
    let followed = live
        .as_ref()
        .map(|live| rebind::follow(config, table, uid, registration, live));
    // Settlement must survive the harness exiting or switching runtimes after receipt.
    // Only new submissions need a live process with the exact pinned identity.
    if let Some(outcome) = recorded_delivery(config, uid, registration, message_id, text, native) {
        return outcome;
    }
    // Turned off: nothing new reaches Pi, even a session still running the
    // extension it loaded before. A recorded receipt above still settles.
    if config.turned_off() {
        return turned_off_outcome(config, uid, registration, message_id, text);
    }
    if native {
        if let Err(outcome) = native_choice::reserve(config, uid, registration, message_id, text) {
            return outcome;
        }
    }
    let Some(binding) = live else {
        return InjectOutcome::Waiting(format!(
            "{name} is not connected. {}",
            config.flavor.reconnect()
        ));
    };
    if let Some(Err(outcome)) = followed {
        return outcome;
    }
    if native && binding.registry.native_continuation != 1 {
        return InjectOutcome::Refused(format!(
            "Reload {name}'s Agent Relay extension to enable native owner messages."
        ));
    }
    enqueue_under_lock(&binding, uid, registration, message_id, text, admit, name).unwrap_or_else(
        || {
            InjectOutcome::InDoubt(format!(
                "{name}'s delivery inbox is unavailable; this message will not be resent."
            ))
        },
    )
}

/// Read receipts even after the harness exits, but only from this registration's pinned
/// runtime and the bindings that succeeded it (`rebind`).
pub fn final_answer(
    config: &PiConfig,
    uid: u32,
    registration: &Registration,
    reference: &str,
) -> Option<String> {
    let directories = pinned_directories(config, uid, registration);
    if directories.is_empty() {
        return None;
    }
    let records: Vec<Delivery> = directories
        .iter()
        .filter_map(|directory| fs::read_dir(directory).ok())
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name().to_string_lossy().ends_with(".json") && e.file_name() != "session.json"
        })
        .filter_map(|e| read(&e.path(), uid))
        .filter(|d: &Delivery| {
            matches!(d.version, 1 | 2)
                && d.session_id == registration.target.id
                && d.state == "recorded"
                && MessageRef::of(&d.message_id) == reference
        })
        .collect();
    if records.len() != 1 {
        return None;
    }
    records.into_iter().next()?.answer
}
