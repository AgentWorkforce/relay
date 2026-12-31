//! Broker endpoint discovery from `$AGENT_RELAY_HOME` claims and connection files.

use super::{non_empty, read};
use crate::relay::workspace::Secret;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

pub(super) const CLAIMS_DIRECTORY: &str = "node-claims";
const CONNECTION_FILE: &str = "connection.json";
const ENROLLMENTS_FILE: &str = "fleet-enrollments.json";

/// One node-claims record. The supervising CLI writes the claim before the
/// broker exists, and a released generation leaves a tombstone so generation
/// numbers are never reused; only the newest generation per node counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeClaim {
    pub node_id: String,
    pub generation: i64,
    /// A tombstone (`released: true`) ends the node's claim sequence.
    pub released: bool,
    pub state_dir: Option<String>,
    pub broker_name: Option<String>,
}

impl NodeClaim {
    /// The claim in `bytes`, or `None` for anything that is not a version 1
    /// claim record with a node id.
    pub fn decode(bytes: &[u8]) -> Option<NodeClaim> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        if value.get("version").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        Some(NodeClaim {
            node_id: non_empty(&value, "node_id")?,
            generation: value.get("generation").and_then(Value::as_i64).unwrap_or(0),
            released: value.get("released").and_then(Value::as_bool) == Some(true),
            state_dir: non_empty(&value, "state_dir"),
            broker_name: non_empty(&value, "broker_name"),
        })
    }
}

/// `raw` as a bare loopback `http(s)` origin — the only place a broker API
/// key may be sent — or `None`: a remote host, user info, a path, a query or
/// a fragment is refused, so a hand-edited or stale connection file cannot
/// carry the key anywhere else.
pub fn loopback_origin(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw.trim()).ok()?;
    let loopback = match url.host()? {
        url::Host::Domain(name) => {
            name.eq_ignore_ascii_case("localhost") || name.eq_ignore_ascii_case("ip6-localhost")
        }
        url::Host::Ipv4(address) => address == std::net::Ipv4Addr::LOCALHOST,
        url::Host::Ipv6(address) => address == std::net::Ipv6Addr::LOCALHOST,
    };
    let bare = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.path().is_empty() || url.path() == "/");
    (matches!(url.scheme(), "http" | "https") && loopback && bare).then_some(url)
}

/// One broker endpoint on this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerSource {
    /// Stable scope for worker identity and `fleet.release`: the claim's node
    /// id, else the state directory that produced the endpoint.
    pub scope: String,
    pub state_dir: PathBuf,
    /// The loopback origin, path `/`.
    pub origin: url::Url,
    /// The broker's own API key, from its connection file.
    pub api_key: Option<Secret>,
    /// The enrolled node (`node_…`), when a claim names one.
    pub node_id: Option<String>,
    /// The claim's `broker_name`, else the enrollment's node name.
    pub node_name: Option<String>,
    /// The workspace (`rw_…`) the node is enrolled in, when known.
    pub workspace_id: Option<String>,
}

impl BrokerSource {
    /// What listings and errors call this broker.
    pub fn display_name(&self) -> &str {
        self.node_name.as_deref().unwrap_or("local broker")
    }
}

/// The scoping fields of one `fleet-enrollments.json` node. The record's
/// `nodeToken` is a credential: the decoder skips it unread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Enrollment {
    node_id: Option<String>,
    node_name: Option<String>,
    workspace_id: Option<String>,
}

#[derive(Deserialize)]
struct EnrollmentStore {
    #[serde(default)]
    nodes: HashMap<String, Enrollment>,
}

impl<'de> Deserialize<'de> for Enrollment {
    /// Reads only `nodeId`, `nodeName` and `relayWorkspaceId`; any other key
    /// is skipped as `IgnoredAny`, and an entry that is not an object, or a
    /// field of the wrong type, reads as absent rather than failing the store.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Enrollment, D::Error> {
        struct EntryVisitor;

        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = Enrollment;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an enrollment record")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Enrollment, A::Error> {
                let mut entry = Enrollment::default();
                while let Some(key) = map.next_key::<String>()? {
                    let slot = match key.as_str() {
                        "nodeId" => &mut entry.node_id,
                        "nodeName" => &mut entry.node_name,
                        "relayWorkspaceId" => &mut entry.workspace_id,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    *slot = match map.next_value::<Value>()? {
                        Value::String(value) if !value.is_empty() => Some(value),
                        _ => None,
                    };
                }
                Ok(entry)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Enrollment, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Enrollment::default())
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Enrollment, E> {
                Ok(Enrollment::default())
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Enrollment, E> {
                Ok(Enrollment::default())
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Enrollment, E> {
                Ok(Enrollment::default())
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Enrollment, E> {
                Ok(Enrollment::default())
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Enrollment, E> {
                Ok(Enrollment::default())
            }

            fn visit_unit<E: de::Error>(self) -> Result<Enrollment, E> {
                Ok(Enrollment::default())
            }
        }

        deserializer.deserialize_any(EntryVisitor)
    }
}

/// `fleet-enrollments.json` as node id → enrollment.
fn enrollments(relay_home: &Path) -> HashMap<String, Enrollment> {
    let Some(bytes) = read(&relay_home.join(ENROLLMENTS_FILE)) else {
        return HashMap::new();
    };
    let Ok(store) = serde_json::from_slice::<EnrollmentStore>(&bytes) else {
        return HashMap::new();
    };
    store
        .nodes
        .into_values()
        .filter_map(|entry| Some((entry.node_id.clone()?, entry)))
        .collect()
}

/// A connection file's loopback origin and API key.
fn connection(state_dir: &Path) -> Option<(url::Url, Option<Secret>)> {
    let value: Value = serde_json::from_slice(&read(&state_dir.join(CONNECTION_FILE))?).ok()?;
    let origin = loopback_origin(value.get("url")?.as_str()?)?;
    Some((origin, non_empty(&value, "api_key").map(Secret::new)))
}

fn latest_claims(claims_dir: &Path) -> BTreeMap<PathBuf, NodeClaim> {
    let mut names: Vec<String> = std::fs::read_dir(claims_dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| name.ends_with(".json"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let mut latest: BTreeMap<String, NodeClaim> = BTreeMap::new();
    for name in names {
        let Some(claim) = read(&claims_dir.join(&name)).and_then(|bytes| NodeClaim::decode(&bytes))
        else {
            continue;
        };
        let newer = match latest.get(&claim.node_id) {
            None => true,
            Some(current) => {
                claim.generation > current.generation
                    || (claim.generation == current.generation && claim.released)
            }
        };
        if newer {
            latest.insert(claim.node_id.clone(), claim);
        }
    }
    let mut claimed: BTreeMap<PathBuf, NodeClaim> = BTreeMap::new();
    for claim in latest.into_values().filter(|claim| !claim.released) {
        let Some(dir) = claim.state_dir.as_deref().map(PathBuf::from) else {
            continue;
        };
        if dir.is_absolute() {
            claimed.entry(dir).or_insert(claim);
        }
    }
    claimed
}

/// Every broker endpoint the relay home's files describe, deduplicated by
/// state directory, in a stable order.
///
/// - The newest claim generation per node names a state dir; when that
///   generation is a tombstone the node was released and contributes
///   nothing. At equal generations the tombstone wins: it ends the sequence.
/// - A state dir without a readable loopback connection file yields nothing:
///   the broker never finished starting, or points somewhere the key must
///   not go. A relative state dir is not an endpoint either.
/// - `<relay home>/connection.json` covers a broker that uses the relay home
///   itself as its state dir.
/// - Without `relay-cli` there are no brokers, so nothing routes through one.
pub fn broker_sources(relay_home: &Path) -> Vec<BrokerSource> {
    if cfg!(not(feature = "relay-cli")) {
        return Vec::new();
    }
    let enrolled = enrollments(relay_home);
    let claimed = latest_claims(&relay_home.join(CLAIMS_DIRECTORY));
    let mut sources = Vec::new();
    for (dir, claim) in &claimed {
        let Some((origin, api_key)) = connection(dir) else {
            continue;
        };
        let enrollment = enrolled.get(&claim.node_id);
        sources.push(BrokerSource {
            scope: claim.node_id.clone(),
            state_dir: dir.clone(),
            origin,
            api_key,
            node_id: Some(claim.node_id.clone()),
            node_name: claim
                .broker_name
                .clone()
                .or_else(|| enrollment.and_then(|entry| entry.node_name.clone())),
            workspace_id: enrollment.and_then(|entry| entry.workspace_id.clone()),
        });
    }
    if !claimed.contains_key(relay_home) {
        if let Some((origin, api_key)) = connection(relay_home) {
            sources.push(BrokerSource {
                scope: relay_home.to_string_lossy().into_owned(),
                state_dir: relay_home.to_path_buf(),
                origin,
                api_key,
                node_id: None,
                node_name: None,
                workspace_id: None,
            });
        }
    }
    sources
}

/// Whether the node claims can be read: none at all is a readable answer;
/// a directory or claim this user cannot read is not, so ownership is
/// unknown rather than empty. Without `relay-cli` no claim is read, so none
/// can leave ownership unknown.
pub(super) fn claims_readable(relay_home: &Path) -> bool {
    if cfg!(not(feature = "relay-cli")) {
        return true;
    }
    let directory = relay_home.join(CLAIMS_DIRECTORY);
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    entries.into_iter().all(|entry| {
        let Ok(entry) = entry else {
            return false;
        };
        let is_claim = entry.file_name().to_string_lossy().ends_with(".json");
        !is_claim
            || match std::fs::File::open(entry.path()) {
                Ok(_) => true,
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            }
    })
}
