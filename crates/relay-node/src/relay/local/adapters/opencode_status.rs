//! Provider workers perform bounded, authenticated GETs. Status is keyed by
//! native session ID. A server or plugin can own many sessions at once.
use super::*;
use crate::relay::{
    harness::opencode::session_work,
    opencode,
    opencode_existing::{self, Api, Binding, HttpTransport, SystemHttp},
};
use serde_json::Value;

pub(crate) struct Evidence(State);
impl Evidence {
    pub(super) fn map(&self) -> WorkObservation {
        observed(self.0)
    }
}

fn parse(rows: &Value, id: &str, plugin: bool, at: i64) -> Option<(i64, Evidence)> {
    let row = rows.get(id)?;
    let kind = row["type"].as_str()?;
    let state = match kind {
        "running" => State::InProgress,
        other => State::harness(session_work(other)),
    };
    let observed = if plugin {
        row["observedAtMs"].as_i64()?
    } else {
        at
    };
    (observed > 0 && observed <= now_ms() && state != State::Unknown)
        .then_some((observed, Evidence(state)))
}

fn read(local: &LocalSessions, b: &Binding, http: &dyn HttpTransport) -> Option<(i64, Value)> {
    let table = local.processes();
    let auth = opencode_existing::route_authorization(table, b).ok()?;
    let path = if b.endpoint.starts_with("unix:") || b.api == Api::V2 {
        "/session/observed-status"
    } else {
        "/session/status"
    };
    let at = now_ms();
    let response = opencode_existing::transport(http, b).request(
        "GET",
        &format!("{}{path}", b.endpoint.trim_end_matches('/')),
        &auth,
        &b.directory,
        None,
        Duration::from_millis(750),
    )?;
    if response.status != 200 || opencode_existing::route_authorization(table, b).ok()? != auth {
        return None;
    }
    Some((at, serde_json::from_slice(&response.body).ok()?))
}

fn collect_open(
    local: &LocalSessions,
    targets: &[&Target],
    result: &mut HashMap<Target, (i64, Evidence)>,
) {
    if !local.config.opencode_open
        || !local.config.opencode.installed()
        || !targets.iter().any(|t| t.kind == SessionKind::OpenCodeOpen)
    {
        return;
    }
    let table = local.processes();
    let processes = opencode::open_processes(&local.config.opencode, table, local.config.uid);
    let mut plugin_holders = HashMap::new();
    for p in &processes {
        for s in &p.sessions {
            plugin_holders
                .entry(&s.session_id)
                .and_modify(|entry| *entry = None)
                .or_insert(Some((p, s)));
        }
    }
    let mut replies = HashMap::new();
    for t in targets
        .iter()
        .copied()
        .filter(|t| t.kind == SessionKind::OpenCodeOpen)
    {
        let Some(Some((p, s))) = plugin_holders.get(&t.id) else {
            continue;
        };
        // Read the held-session map once per proven plugin incarnation.
        if !replies.contains_key(&p.pid) {
            let reply = opencode::plugin_candidate(p, s, "", "")
                .ok()
                .and_then(|candidate| read(local, &candidate, &SystemHttp));
            replies.insert(p.pid, reply);
        }
        let Some(Some((at, rows))) = replies.get(&p.pid) else {
            continue;
        };
        if let Some(value) = parse(rows, &t.id, true, *at) {
            result.insert(t.clone(), value);
        }
    }
}

fn collect_managed(
    local: &LocalSessions,
    targets: &[&Target],
    result: &mut HashMap<Target, (i64, Evidence)>,
) {
    let Some(managed) = &local.managed else {
        return;
    };
    for t in targets
        .iter()
        .copied()
        .filter(|t| t.kind == SessionKind::OpenCode)
    {
        let Some(ManagedBinding::OpenCode(binding)) = managed.binding(t) else {
            continue;
        };
        let Some((at, rows)) = read(local, &binding, &SystemHttp) else {
            continue;
        };
        if let Some(value) = parse(&rows, &t.id, false, at) {
            result.insert(t.clone(), value);
        }
    }
}

impl KindEvidence for Evidence {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        let mut result = HashMap::new();
        collect_open(local, targets, &mut result);
        collect_managed(local, targets, &mut result);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn observations_require_an_explicit_matching_state_and_event_time() {
        let now = now_ms();
        for (kind, expected) in [
            ("busy", State::InProgress),
            ("running", State::InProgress),
            ("retry", State::InProgress),
            ("idle", State::Idle),
        ] {
            let rows = json!({"ses_mine":{"type":kind,"observedAtMs":now-1200}});
            let (at, e) = parse(&rows, "ses_mine", true, now).unwrap();
            assert_eq!((at, e.map().state), (now - 1200, expected));
            assert_eq!(parse(&rows, "ses_mine", false, now).unwrap().0, now);
            assert!(parse(&rows, "ses_other", false, now).is_none());
        }
        for rows in [
            json!({}),
            json!({"s":{"type":"waiting"}}),
            json!({"s":null}),
        ] {
            assert!(parse(&rows, "s", false, now).is_none());
        }
        assert!(parse(&json!({"s":{"type":"busy"}}), "s", true, now).is_none());
        assert!(parse(
            &json!({"s":{"type":"busy","observedAtMs":now+60000}}),
            "s",
            true,
            now
        )
        .is_none());
    }
}
