//! Devin spawn identity records, control-socket exchange, and guarded delivery.

use super::MARKER;
use crate::relay::devin::{is_session_id, DevinConfig};
use crate::relay::existing_session::platform::{MetadataExt, OpenOptionsExt};
use crate::relay::inject::{InjectOutcome, NativeAdmission};
use crate::relay::process::ProcessTable;
use crate::relay::spawn::launch::SpawnedProcess;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub launch_id: String,
    pub session_id: String,
    pub host: SpawnedProcess,
    pub child: SpawnedProcess,
    pub socket: PathBuf,
    pub executable: PathBuf,
}

pub fn runtime(config: &DevinConfig) -> PathBuf {
    config.data_dir.join("relay").join("spawned")
}

/// Legacy runtime directory written by Agent Relay Dev before dev-specific
/// provider paths were removed. Consulted only by Development builds so live
/// pre-upgrade detached hosts can still be recovered, messaged, and stopped.
pub fn legacy_dev_runtime(config: &DevinConfig) -> PathBuf {
    config.data_dir.join("relay").join("spawned-dev")
}

fn private(path: &Path, directory: bool) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.uid() == crate::relay::peer::current_uid()
            && m.mode() & 0o077 == 0
            && if directory { m.is_dir() } else { m.is_file() }
    })
}

pub(super) fn read_record(path: &Path) -> Option<Record> {
    if !private(path.parent()?, true) || !private(path, false) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    serde_json::from_reader(file.take(16_385)).ok()
}

#[cfg_attr(windows, allow(dead_code))] // Only the Unix ACP host writes one.
pub(super) fn write_record(path: &Path, record: &Record) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    serde_json::to_writer(&mut file, record)?;
    file.sync_all()?;
    std::fs::rename(tmp, path)
}

pub(super) fn verified(record: &Record, table: &dyn ProcessTable) -> bool {
    let uid = crate::relay::peer::current_uid();
    record.host.is(table.process(record.host.pid))
        && record.child.is(table.process(record.child.pid))
        && table.process(record.host.pid).is_some_and(|p| p.uid == uid)
        && table
            .process(record.child.pid)
            .is_some_and(|p| p.uid == uid && p.parent == record.host.pid)
        && table.environment_var(record.host.pid, MARKER).as_deref() == Some(&record.launch_id)
        && table.environment_var(record.child.pid, MARKER).as_deref() == Some(&record.launch_id)
        && std::fs::canonicalize(&record.executable).is_ok_and(|expected| {
            table
                .executable(record.child.pid)
                .and_then(|p| std::fs::canonicalize(p).ok())
                == Some(expected)
        })
        && !table.zombie(record.host.pid)
        && !table.zombie(record.child.pid)
}

/// One request to the host's control socket, admitted only from the host
/// the kernel reports at the other end.
#[cfg(unix)]
pub(super) fn exchange(record: &Record, table: &dyn ProcessTable, request: Value) -> Option<Value> {
    exchange_checked(record, table, request, &|| true)
}

#[cfg(unix)]
fn exchange_checked(
    record: &Record,
    table: &dyn ProcessTable,
    request: Value,
    admit: &dyn Fn() -> bool,
) -> Option<Value> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    if !verified(record, table) {
        return None;
    }
    let metadata = std::fs::symlink_metadata(&record.socket).ok()?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != crate::relay::peer::current_uid()
        || metadata.mode() & 0o077 != 0
    {
        return None;
    }
    let mut stream = UnixStream::connect(&record.socket).ok()?;
    let peer = crate::relay::peer::peer_credentials(&stream).ok()?;
    if peer.uid != crate::relay::peer::current_uid() || peer.pid != Some(record.host.pid) {
        return None;
    }
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .ok()?;
    if !admit() {
        return None;
    }
    writeln!(stream, "{request}").ok()?;
    let mut response = String::new();
    BufReader::new(stream)
        .take(32_769)
        .read_line(&mut response)
        .ok()?;
    serde_json::from_str(&response).ok()
}

/// No host runs on Windows, where Devin is not available: nothing answers.
#[cfg(windows)]
pub(super) fn exchange(
    _record: &Record,
    _table: &dyn ProcessTable,
    _request: Value,
) -> Option<Value> {
    None
}

#[cfg(windows)]
fn exchange_checked(
    record: &Record,
    table: &dyn ProcessTable,
    request: Value,
    _admit: &dyn Fn() -> bool,
) -> Option<Value> {
    exchange(record, table, request)
}

fn deliver_from_runtime(
    dir: &Path,
    table: &dyn ProcessTable,
    session: &str,
    id: &str,
    text: &str,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
) -> Option<InjectOutcome> {
    let path = dir.join(format!("{session}.json"));
    if !path.exists() {
        return None;
    }
    let Some(record) = read_record(&path).filter(|r| r.session_id == session) else {
        return Some(InjectOutcome::Refused(
            "Devin spawn ownership could not be verified".into(),
        ));
    };
    let denied = std::sync::Mutex::new(None);
    let check = || {
        if let Some(admit) = admit {
            if let Err(outcome) = admit.check() {
                *denied.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
                return false;
            }
        }
        true
    };
    let response = exchange_checked(
        &record,
        table,
        json!({"op":"prompt", "id":id, "text":text}),
        &check,
    );
    if let Some(outcome) = denied.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Some(observe_receipt(&record, table, id).unwrap_or(outcome));
    }
    Some(
        match response
            .and_then(|v| v["status"].as_str().map(str::to_string))
            .as_deref()
        {
            Some("delivered") => InjectOutcome::Delivered,
            Some("accepted") => InjectOutcome::Accepted("Devin ACP host queued this turn".into()),
            Some("refused") => InjectOutcome::Refused("Devin ACP refused the turn".into()),
            Some("in_doubt") | None => InjectOutcome::InDoubt(
                "Devin ACP handoff could not be confirmed; it will not be repeated".into(),
            ),
            _ => InjectOutcome::Waiting("Devin ACP host is not ready".into()),
        },
    )
}

pub(super) fn observe_receipt(
    record: &Record,
    table: &dyn ProcessTable,
    id: &str,
) -> Option<InjectOutcome> {
    let response = exchange(record, table, json!({"op":"receipt", "id": id}))?;
    match response["receipt"].as_str()? {
        "delivered" => Some(InjectOutcome::Delivered),
        "accepted" => Some(InjectOutcome::Accepted(
            "Devin ACP host queued this turn".into(),
        )),
        "refused" => Some(InjectOutcome::Refused("Devin ACP refused the turn".into())),
        "in_doubt" => Some(InjectOutcome::InDoubt(
            "Devin ACP handoff could not be confirmed; it will not be repeated".into(),
        )),
        _ => None,
    }
}

pub fn deliver(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    session: &str,
    id: &str,
    text: &str,
) -> Option<InjectOutcome> {
    deliver_with_legacy_dev(config, table, session, id, text, false)
}

pub(crate) fn deliver_with_legacy_dev(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    session: &str,
    id: &str,
    text: &str,
    include_legacy_dev: bool,
) -> Option<InjectOutcome> {
    deliver_guarded(config, table, session, id, text, include_legacy_dev, None)
}

pub(super) fn deliver_guarded(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    session: &str,
    id: &str,
    text: &str,
    include_legacy_dev: bool,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
) -> Option<InjectOutcome> {
    if !is_session_id(session) {
        return None;
    }
    if let Some(outcome) = deliver_from_runtime(&runtime(config), table, session, id, text, admit) {
        return Some(outcome);
    }
    if include_legacy_dev {
        return deliver_from_runtime(&legacy_dev_runtime(config), table, session, id, text, admit);
    }
    None
}
