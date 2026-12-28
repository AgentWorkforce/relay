//! Opt-in local status reports. No command execution, registration, input,
//! directory lookup, or transport authority. Trusted linked adapters use
//! extension::install instead.
use super::extension::{valid_id, valid_name};
use crate::relay::{
    daemon::Config,
    session_status::{SessionWorkSource, SessionWorkState, WorkObservation, TTL},
    sessions::DiscoveredSession,
    store::{SessionKind, Target},
};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
};

const MAX_BYTES: u64 = 128 * 1024;
const ENV: &str = "AGENT_RELAY_STATUS_REPORTS";
pub(crate) type Samples = HashMap<Target, (i64, WorkObservation)>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u32,
    observed_at_ms: i64,
    sessions: Vec<Row>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    title: String,
    state: SessionWorkState,
}

/// A configured name owns exactly one file, never a caller-selected path.
pub(crate) struct Reports {
    root: PathBuf,
    names: Vec<String>,
    last: Mutex<HashMap<String, i64>>,
}
impl Reports {
    pub fn configured(config: &Config) -> Self {
        let mut names = Vec::new();
        if let Some(list) = config.env.get(ENV) {
            for name in list.split(',').map(str::trim) {
                if valid_name(name) && !names.iter().any(|n| n == name) && names.len() < 32 {
                    names.push(name.to_owned());
                }
            }
        }
        Self {
            root: config.app_data_dir.join("status-reports"),
            names,
            last: Default::default(),
        }
    }
    pub fn enabled(&self) -> bool {
        !self.names.is_empty()
    }
    pub fn read(&self) -> (Vec<DiscoveredSession>, Samples) {
        let mut rows = Vec::new();
        let mut samples = HashMap::new();
        for name in &self.names {
            let Some(bytes) = read_file(&self.root.join(format!("{name}.json"))) else {
                continue;
            };
            let now = crate::relay::state::now_ms();
            let Some(report) = parse(&bytes, now) else {
                continue;
            };
            let at = report.observed_at_ms;
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            if last.get(name).is_some_and(|prev| at < *prev) {
                continue;
            }
            last.insert(name.clone(), at);
            drop(last);
            for row in report.sessions {
                let target =
                    Target::new(SessionKind::External, format!("report:{name}:{}", row.id));
                samples.insert(
                    target.clone(),
                    (
                        at,
                        WorkObservation {
                            state: row.state,
                            source: SessionWorkSource::External,
                        },
                    ),
                );
                rows.push(DiscoveredSession {
                    target,
                    title: row.title,
                    directory: None,
                    updated_at_ms: Some(at),
                    live: false,
                    holder: None,
                    host: Some(name.clone()),
                });
            }
        }
        (rows, samples)
    }
}

fn read_file(path: &Path) -> Option<Vec<u8>> {
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

pub(crate) fn fresh(at: i64, now: i64) -> bool {
    at <= now && now.saturating_sub(at) < TTL.as_millis() as i64
}

fn parse(bytes: &[u8], now: i64) -> Option<Snapshot> {
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let report: Snapshot = serde_json::from_slice(bytes).ok()?;
    if report.version != 1 || !fresh(report.observed_at_ms, now) || report.sessions.len() > 128 {
        return None;
    }
    let mut ids = HashSet::new();
    for row in &report.sessions {
        if !valid_id(&row.id)
            || !ids.insert(&row.id)
            || row.title.trim().is_empty()
            || row.title.len() > 512
            || row.title.chars().any(char::is_control)
        {
            return None;
        }
    }
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_bounded_reports_and_no_heartbeat_from_rereading() {
        let row = json!({"id":"s1","title":"task","state":"in_progress"});
        let good = json!({"version":1,"observed_at_ms":100,"sessions":[row]});
        let accepted =
            |value: &serde_json::Value, now| parse(value.to_string().as_bytes(), now).is_some();
        assert!(accepted(&good, 30099));
        assert!(!accepted(&good, 30100));
        assert!(!accepted(&good, 99));
        assert!(parse(b"{", 100).is_none());
        assert!(parse(&vec![b' '; MAX_BYTES as usize + 1], 100).is_none());
        for bad in [
            json!({"version":2,"observed_at_ms":100,"sessions":[]}),
            json!({"version":1,"observed_at_ms":100,"sessions":[row,row]}),
            json!({"version":1,"observed_at_ms":100,"sessions":vec![row.clone();129]}),
        ] {
            assert!(!accepted(&bad, 100));
        }
        for (key, value) in [
            ("id", "bar:1"),
            ("id", "../escape"),
            ("title", "\n"),
            ("state", "pretend"),
            ("kind", "codex"),
            ("directory", "/"),
            ("live", "true"),
        ] {
            let mut bad = good.clone();
            bad["sessions"][0][key] = value.into();
            assert!(!accepted(&bad, 100), "{bad}");
        }
    }

    #[test]
    fn a_bad_or_expired_source_cannot_erase_or_impersonate_another() {
        let temp = tempfile::tempdir().unwrap();
        let reports = Reports {
            root: temp.path().into(),
            names: vec!["foo".into(), "bar".into()],
            last: Default::default(),
        };
        let now = crate::relay::state::now_ms();
        let write = |name: &str, at: i64| {
            std::fs::write(temp.path().join(format!("{name}.json")),
            json!({"version":1,"observed_at_ms":at,"sessions":[{"id":"same","title":"unit","state":"idle"}]}).to_string()).unwrap()
        };
        write("foo", now);
        write("bar", now);
        write("unlisted", now);
        let (rows, samples) = reports.read();
        assert_eq!(samples.len(), 2);
        assert!(rows
            .iter()
            .all(|r| !r.live && !r.target.is_valid() && r.target.upload_key().is_none()));
        let only_bar = || {
            let (rows, _) = reports.read();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].target.id, "report:bar:same");
        };
        write("foo", now - 1);
        only_bar();
        std::fs::write(temp.path().join("foo.json"), "bad").unwrap();
        only_bar();
        write("foo", now - 30001);
        only_bar();
        write("bar", now - 30001);
        assert!(reports.read().0.is_empty());
    }
}
