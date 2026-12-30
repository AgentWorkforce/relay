//! Workspace roster reading and caching for `GET /agents`.

use super::{Outbound, OutboundError, ROSTER_CACHE, ROSTER_WAIT};
use crate::relay::activity::publication::roster_rows;
use crate::relay::people::RosterAgent;
use crate::relay::sdk_gaps;
use crate::relay::state::now_ms;
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Instant;

#[derive(Clone)]
struct CachedRoster {
    expires: Instant,
    fetched_at_ms: i64,
    items: Vec<Value>,
}

/// A roster read in flight, which every request for the same roster joins.
type RosterRead = Shared<BoxFuture<'static, Result<(i64, Vec<Value>), OutboundError>>>;

/// The workspace rosters `GET /agents` read: the last answer for each
/// origin, key and idle choice, kept past its cache window as the
/// last-known roster, and the reads in flight.
#[derive(Default)]
pub(super) struct Rosters {
    cached: HashMap<String, CachedRoster>,
    reading: HashMap<String, RosterRead>,
}

/// A roster for `GET /agents`: its items, when they were read, and whether
/// they are the last-known roster because a fresh read did not finish.
pub(crate) struct RosterAnswer {
    fetched_at_ms: i64,
    pub(crate) items: Vec<Value>,
    stale: bool,
}

/// Whether a failed roster read may be answered with the last-known roster:
/// a timeout, a transport failure or a server error. A refusal (a revoked
/// key) is reported, never hidden behind an old answer.
fn transient(error: &OutboundError) -> bool {
    error.status >= 500
}

fn query_value<'a>(query: &'a [(String, String)], key: &str) -> Option<&'a str> {
    query
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn format_agent_row(
    registration: &Registration,
    agent: RosterAgent,
    include_idle: bool,
    where_runs: Option<&str>,
    search: &str,
) -> Option<Value> {
    let is_self = registration.answers_to(&agent.name);
    let location = if is_self {
        "this_computer"
    } else {
        agent.where_runs.as_str()
    };
    let status = if is_self {
        "active".to_string()
    } else {
        agent.status.clone()
    };
    if !include_idle && status != "active" {
        return None;
    }
    if where_runs.is_some_and(|w| w != location) {
        return None;
    }
    if !search.is_empty()
        && !agent.name.to_lowercase().contains(search)
        && !agent.description.to_lowercase().contains(search)
    {
        return None;
    }
    let mut row = json!({
        "name": agent.name,
        "address": agent.address,
        "kind": agent.kind,
        "where": location,
        "status": status,
        "last_seen_ms": agent.last_seen_ms,
        "description": agent.description,
        "is_self": is_self,
    });
    // What a live agent is doing, only when its desktop says.
    if let Some(activity) = agent.activity {
        row["activity"] = json!(activity);
    }
    Some(row)
}

impl Outbound {
    /// `GET /agents`: the workspace the caller's own registration is in,
    /// read with that registration's key (so a session never sees a
    /// workspace the app switched to later), cached for 30 s.
    pub async fn agents(
        &self,
        pid: i32,
        uid: u32,
        query: &[(String, String)],
    ) -> Result<Value, OutboundError> {
        let (session, registration, _) = self.authorize(pid, uid).await?;
        self.admit(&session.target.key())?;
        // A gate agent has no workspace key: relaygate answers the roster
        // to its own token, filtered to the agents it may reach.
        let gate = registration.gate.is_some();
        let key = self.roster_key(&registration, gate)?;
        let where_runs = query_value(query, "where").filter(|w| !w.is_empty());
        if where_runs.is_some_and(|w| !["this_computer", "cloud", "other_desktop"].contains(&w)) {
            return Err(OutboundError::new(
                400,
                "invalid_where",
                "where must be this_computer, cloud, or other_desktop.",
            ));
        }
        let include_idle = query_value(query, "include_idle") == Some("1");
        let base = registration.base_url.clone();
        let RosterAnswer {
            fetched_at_ms,
            items,
            stale,
        } = if gate {
            self.gate_roster(&base, &registration.name, &key, include_idle)
                .await?
        } else {
            self.roster(&base, &key, include_idle).await?
        };
        let local = self.local_roster_names(&registration, &base, &key, gate);
        let mut agents = roster_rows(&self.core, &items, &local, None);
        if !agents.iter().any(|a| a.name == registration.display_name()) {
            agents.push(self.core.own_roster_row(&registration));
        }
        let search = query_value(query, "q")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let rows: Vec<Value> = agents
            .into_iter()
            .filter_map(|agent| {
                format_agent_row(&registration, agent, include_idle, where_runs, &search)
            })
            .collect();
        // This computer's agents not reading their relay messages are marked.
        let rows = self.core.mark_inbox_stalls(rows);
        Ok(json!({"agents": rows, "fetched_at_ms": fetched_at_ms, "stale": stale}))
    }

    fn roster_key(
        &self,
        registration: &Registration,
        gate: bool,
    ) -> Result<Secret, OutboundError> {
        let key = if gate {
            self.core.store.read(|s| s.token(&registration.name))
        } else {
            self.core.key_for(registration)
        };
        key.ok_or_else(|| {
            OutboundError::new(
                401,
                "not_signed_in",
                "Agent Relay is not signed in to a workspace.",
            )
        })
    }

    /// This computer's agents are the registrations whose sessions the
    /// delivery pass last found running (`missing_since` unset), and the
    /// caller itself. Discovering every session here instead waited on
    /// the Codex app's owner discovery, tens of seconds on a busy
    /// computer, on every request.
    fn local_roster_names(
        &self,
        registration: &Registration,
        base: &str,
        key: &Secret,
        gate: bool,
    ) -> HashMap<String, bool> {
        self.core.store.read(|store| {
            store
                .registrations
                .iter()
                .filter(|r| {
                    (r.missing_since.is_none() || r.name == registration.name)
                        && r.base_url == base
                        && if gate {
                            r.gate.is_some()
                        } else {
                            self.core.key_for(r).as_ref() == Some(key)
                        }
                })
                .flat_map(|r| r.names().into_iter().map(|name| (name, true)))
                .collect()
        })
    }

    /// The workspace's agents, cached per origin, key and idle choice; the
    /// cache window starts when a read completes. One read per roster runs
    /// at a time, and a request waits on it for at most `ROSTER_WAIT`: past
    /// that, or when the read fails transiently, the last-known roster
    /// answers, marked stale.
    pub(crate) async fn roster(
        &self,
        base: &str,
        key: &Secret,
        include_idle: bool,
    ) -> Result<RosterAnswer, OutboundError> {
        let cache_key = format!("{base}\n{}\n{include_idle}", key.expose());
        self.roster_cached_as(base, key, cache_key, include_idle)
            .await
    }

    /// [`Outbound::roster`] read with a gate agent's `rg_` token, cached
    /// under the agent's name instead: the token changes at every renewal,
    /// and one copy per agent is kept, not one per token it ever held.
    async fn gate_roster(
        &self,
        base: &str,
        name: &str,
        token: &Secret,
        include_idle: bool,
    ) -> Result<RosterAnswer, OutboundError> {
        let cache_key = format!("{base}\ngate:{name}\n{include_idle}");
        self.roster_cached_as(base, token, cache_key, include_idle)
            .await
    }

    async fn roster_cached_as(
        &self,
        base: &str,
        key: &Secret,
        cache_key: String,
        include_idle: bool,
    ) -> Result<RosterAnswer, OutboundError> {
        let (last, read) = {
            let mut rosters = self
                .rosters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let last = rosters.cached.get(&cache_key).cloned();
            if let Some(cached) = &last {
                if cached.expires > (self.clock)() {
                    return Ok(RosterAnswer {
                        fetched_at_ms: cached.fetched_at_ms,
                        items: cached.items.clone(),
                        stale: false,
                    });
                }
            }
            let read = rosters
                .reading
                .entry(cache_key.clone())
                .or_insert_with(|| self.start_roster_read(&cache_key, base, key, include_idle))
                .clone();
            (last, read)
        };
        let failure = match tokio::time::timeout(ROSTER_WAIT, read).await {
            Ok(Ok((fetched_at_ms, items))) => {
                return Ok(RosterAnswer {
                    fetched_at_ms,
                    items,
                    stale: false,
                })
            }
            Ok(Err(error)) if !transient(&error) => return Err(error),
            Ok(Err(error)) => error,
            Err(_) => OutboundError::new(
                504,
                "relaycast_slow",
                format!(
                    "Agent Relay did not list the workspace's agents within {} s; retry in a moment.",
                    ROSTER_WAIT.as_secs()
                ),
            ),
        };
        match last {
            Some(cached) => Ok(RosterAnswer {
                fetched_at_ms: cached.fetched_at_ms,
                items: cached.items,
                stale: true,
            }),
            None => Err(failure),
        }
    }

    /// Starts reading one roster on its own task, so a request that stops
    /// waiting does not cancel it: its answer is cached for the next one.
    fn start_roster_read(
        &self,
        cache_key: &str,
        base: &str,
        key: &Secret,
        include_idle: bool,
    ) -> RosterRead {
        let rosters = self.rosters.clone();
        let core = self.core.clone();
        let clock = self.clock.clone();
        let (cache_key, base, key) = (cache_key.to_string(), base.to_string(), key.clone());
        let task = tokio::spawn(async move {
            let result = async {
                let workspace = core.relaycast_scope(&base, &key);
                if !core.relaycast_poll_allowed(&workspace) {
                    return Err(OutboundError::new(
                        429,
                        "rate_limited",
                        "The workspace's agent roster is paused while its request limit recovers.",
                    ));
                }
                let http = sdk_gaps::http(&base, &key).map_err(|e| OutboundError::relaycast(&e))?;
                let read =
                    sdk_gaps::list_agents(&http, if include_idle { "all" } else { "active" }).await;
                core.observe_relaycast_result(&workspace, &read);
                read.map_err(|e| OutboundError::relaycast(&e))
            }
            .await;
            let mut rosters = rosters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            rosters.reading.remove(&cache_key);
            let items = result?;
            let fetched_at_ms = now_ms();
            rosters.cached.insert(
                cache_key,
                CachedRoster {
                    expires: clock() + ROSTER_CACHE,
                    fetched_at_ms,
                    items: items.clone(),
                },
            );
            Ok((fetched_at_ms, items))
        });
        async move {
            task.await.unwrap_or_else(|_| {
                Err(OutboundError::new(
                    502,
                    "relaycast_error",
                    "The workspace's agents could not be read.",
                ))
            })
        }
        .boxed()
        .shared()
    }
}
