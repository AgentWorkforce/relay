use super::random_uuid;
use serde::{Deserialize, Serialize};

/// A relayfile subscription, journaled before anything external is created
/// and kept until setup or cleanup finishes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Integration {
    pub id: String,
    pub provider: String,
    pub resource: String,
    #[serde(rename = "workspaceID")]
    pub workspace_id: String,
    #[serde(rename = "pathGlob", default, skip_serializing_if = "Option::is_none")]
    pub path_glob: Option<String>,
    /// None means an older writer omitted the field; Some([]) is explicitly broad.
    #[serde(
        rename = "eventTypes",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub event_types: Option<Vec<String>>,
    #[serde(
        rename = "inboundURL",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub inbound_url: Option<String>,
    #[serde(
        rename = "writebackURL",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub writeback_url: Option<String>,
    #[serde(rename = "webhookID", default, skip_serializing_if = "Option::is_none")]
    pub webhook_id: Option<String>,
    #[serde(
        rename = "cloudSubscriptionID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cloud_subscription_id: Option<String>,
    #[serde(
        rename = "subscriptionID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<bool>,
    /// A terminal provider event was delivered; cleanup must converge even
    /// if its first cloud request or the process stops before `ready` flips.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<bool>,
    /// true: removal-origin work requires a new eligible removal decision.
    /// false: explicit ordinary setup/unsubscribe. None: legacy unknown.
    #[serde(
        rename = "removalCleanup",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub removal_cleanup: Option<bool>,
    /// Local merge lineage only. This never authorizes background cleanup.
    /// A successful no-effect rollback can restore legacy None without a
    /// stale handle resurrecting that same hold, or clearing a later hold.
    #[serde(
        rename = "removalCleanupRevision",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub removal_cleanup_revision: Option<RemovalCleanupRevision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalCleanupRevision {
    id: String,
    #[serde(rename = "rolledBack")]
    rolled_back: bool,
}

impl Integration {
    pub fn new(provider: &str, resource: &str, workspace_id: &str) -> Integration {
        Integration {
            id: random_uuid(),
            provider: provider.into(),
            resource: resource.into(),
            workspace_id: workspace_id.into(),
            path_glob: None,
            event_types: Some(Vec::new()),
            inbound_url: None,
            writeback_url: None,
            webhook_id: None,
            cloud_subscription_id: None,
            subscription_id: None,
            ready: None,
            terminal: None,
            removal_cleanup: Some(false),
            removal_cleanup_revision: None,
        }
    }

    pub(crate) fn hold_for_removal(&mut self) {
        self.ready = Some(false);
        self.removal_cleanup = Some(true);
        self.removal_cleanup_revision = Some(RemovalCleanupRevision {
            id: random_uuid(),
            rolled_back: false,
        });
    }

    pub(crate) fn begin_unsubscribe(&mut self) {
        self.ready = Some(false);
        self.removal_cleanup = Some(false);
        if self
            .removal_cleanup_revision
            .as_ref()
            .is_some_and(|revision| !revision.rolled_back)
        {
            self.removal_cleanup_revision = None;
        }
    }

    /// Caller already proved exact owner, credentials and zero remote effect.
    pub(crate) fn rolled_back_to(&self, original: &Self) -> Self {
        let mut restored = original.clone();
        if original.removal_cleanup == Some(true) {
            return restored;
        }
        let mut revision =
            self.removal_cleanup_revision
                .clone()
                .unwrap_or_else(|| RemovalCleanupRevision {
                    id: random_uuid(),
                    rolled_back: false,
                });
        revision.rolled_back = true;
        restored.removal_cleanup_revision = Some(revision);
        restored
    }

    /// Legacy records with no filter retain the broad subscription contract.
    pub fn effective_event_types(&self) -> &[String] {
        self.event_types.as_deref().unwrap_or_default()
    }

    /// The Relaycast webhook name earlier versions created per subscription.
    pub fn webhook_name(&self) -> String {
        format!("desktop-integration-{}", self.id)
    }
}

/// Legacy writers cannot clear a field they do not know. Explicit empty lists
/// remain meaningful, and a removed integration is never resurrected.
pub(super) fn preserve_filters(result: &mut super::Store, sources: &[&super::Store]) {
    for registration in &mut result.registrations {
        for entry in registration.integrations.iter_mut().flatten() {
            // A legacy omission cannot turn removal work into an ordinary
            // background retry. Explicit false is a deliberate local clear.
            if entry.removal_cleanup.is_none() {
                entry.removal_cleanup = sources
                    .iter()
                    .flat_map(|store| &store.registrations)
                    .filter(|old| {
                        old.agent_id == registration.agent_id
                            && old.base_url == registration.base_url
                            && old.target == registration.target
                    })
                    .flat_map(|old| old.integrations.iter().flatten())
                    .find(|old| {
                        old.id == entry.id
                            && old.provider == entry.provider
                            && old.workspace_id == entry.workspace_id
                            && old.path_glob == entry.path_glob
                            && old.removal_cleanup == Some(true)
                    })
                    .map(|_| true);
            }
            if entry.event_types.is_some() {
                continue;
            }
            entry.event_types = sources
                .iter()
                .flat_map(|store| &store.registrations)
                .filter(|old| old.agent_id == registration.agent_id)
                .flat_map(|old| old.integrations.iter().flatten())
                .find(|old| {
                    old.id == entry.id
                        && old.provider == entry.provider
                        && old.workspace_id == entry.workspace_id
                        && old.path_glob == entry.path_glob
                        && old.event_types.is_some()
                })
                .and_then(|old| old.event_types.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    /// Round-trip exact filters while preserving the meaning of a legacy omitted field.
    fn event_filters_survive_storage_and_legacy_entries_remain_broad() {
        let mut integration = Integration::new("jira", "/jira/issues/**", "rw_test");
        integration.event_types = Some(vec!["comment.created".into()]);
        let mut value = serde_json::to_value(&integration).unwrap();
        assert_eq!(value["eventTypes"], serde_json::json!(["comment.created"]));
        assert_eq!(
            serde_json::from_value::<Integration>(value.clone()).unwrap(),
            integration
        );
        value.as_object_mut().unwrap().remove("eventTypes");
        assert!(serde_json::from_value::<Integration>(value)
            .unwrap()
            .event_types
            .is_none());
    }
    #[test]
    /// Cover both merge fast paths, concurrent writes, explicit clearing and removal.
    fn merge_preserves_omitted_filters_but_respects_explicit_empty_and_removal() {
        use super::super::{Registration, SessionKind, Store, Target};
        let registration: Registration = serde_json::from_value(serde_json::json!({
            "name": "agent",
            "agentID": "a1",
            "target": serde_json::to_value(Target::new(SessionKind::Codex,"session")).unwrap(),
            "baseURL": "https://relay.test",
            "registeredAt": "2026-11-05T00:00:00Z",
        }))
        .unwrap();
        let mut base = Store::default();
        let mut registration = registration;
        let mut integration = Integration::new("jira", "/jira/**", "rw_test");
        integration.event_types = Some(vec!["comment.created".into()]);
        registration.integrations = Some(vec![integration]);
        base.registrations.push(registration);
        let mut legacy = base.clone();
        legacy.registrations[0].integrations.as_mut().unwrap()[0].event_types = None;
        let mut concurrent = base.clone();
        concurrent.auto_activate = Some(true);
        for merged in [
            Store::merged(&base, &legacy, &base),
            Store::merged(&base, &base, &legacy),
            Store::merged(&base, &concurrent, &legacy),
        ] {
            assert_eq!(
                merged.registrations[0].integrations.as_ref().unwrap()[0].effective_event_types(),
                &["comment.created"]
            );
        }
        let mut explicit = base.clone();
        explicit.registrations[0].integrations.as_mut().unwrap()[0].event_types = Some(vec![]);
        assert!(Store::merged(&base, &explicit, &base).registrations[0]
            .integrations
            .as_ref()
            .unwrap()[0]
            .effective_event_types()
            .is_empty());
        let mut removed = base.clone();
        removed.registrations[0].integrations = None;
        assert!(Store::merged(&base, &removed, &base).registrations[0]
            .integrations
            .is_none());
    }
}

#[cfg(test)]
mod removal_provenance_tests {
    use super::super::{Registration, SessionKind, Store, Target};
    use super::*;
    #[test]
    fn n6_removal_cleanup_marker_roundtrip_legacy_omission_and_entry_retirement() {
        let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
        assert_eq!(entry.removal_cleanup, Some(false));
        entry.removal_cleanup = Some(true);
        let mut owner:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","target":serde_json::to_value(Target::new(SessionKind::Codex,"session")).unwrap(),"baseURL":"https://relay.test","registeredAt":"2026-12-03T00:00:00Z"})).unwrap();
        owner.integrations = Some(vec![entry.clone()]);
        let mut base = Store::default();
        base.registrations.push(owner);
        assert_eq!(
            serde_json::from_value::<Integration>(serde_json::to_value(&entry).unwrap()).unwrap(),
            entry
        );
        for path in ["ours-fast", "theirs-fast", "full"] {
            let mut legacy = base.clone();
            legacy.registrations[0].integrations.as_mut().unwrap()[0].removal_cleanup = None;
            let mut other = base.clone();
            if path == "full" {
                legacy.allow_self_registration = Some(false);
                other.show_relay_messages = Some(false);
            }
            for reverse in [false, true] {
                let merged = if reverse {
                    Store::merged(&base, &other, &legacy)
                } else {
                    Store::merged(&base, &legacy, &other)
                };
                assert_eq!(
                    merged.registrations[0].integrations.as_ref().unwrap()[0].removal_cleanup,
                    Some(true),
                    "{path}/{reverse}"
                );
            }
        }
        let mut cleared = base.clone();
        cleared.registrations[0].integrations.as_mut().unwrap()[0].removal_cleanup = Some(false);
        assert_eq!(
            Store::merged(&base, &cleared, &base).registrations[0]
                .integrations
                .as_ref()
                .unwrap()[0]
                .removal_cleanup,
            Some(false)
        );
        let mut gone = base.clone();
        gone.registrations[0].integrations = None;
        assert!(Store::merged(&base, &gone, &base).registrations[0]
            .integrations
            .is_none());
    }
}

// The persisted negative marker already means unfinished removal. Normalize
// only its redundant ready projection; absent/false markers retain legacy meaning.
pub(super) fn normalize_removal_ready(store: &mut super::Store) {
    for entry in store
        .registrations
        .iter_mut()
        .flat_map(|r| r.integrations.iter_mut().flatten())
    {
        if entry.removal_cleanup == Some(true) {
            entry.ready = Some(false);
        }
    }
}

// Registration rows are merged as a whole. Reconcile this negative provenance
// field separately so an unrelated stale metadata edit cannot erase it. A
// deliberate false transition must have observed true in the common baseline.
/// Choose only positive lineage. Omitting a revision cannot fabricate a
/// rollback. Within a generation, its successful rollback beats a stale hold;
/// a newly held distinct generation cannot be cleared by the older rollback.
fn removal_revision_source<'a>(
    before: Option<&'a Integration>,
    sides: [Option<&'a Integration>; 2],
) -> Option<&'a Integration> {
    let valid = |entry: &&Integration| {
        entry.removal_cleanup_revision.as_ref().is_some_and(|r| {
            !r.id.is_empty() && (r.rolled_back == (entry.removal_cleanup != Some(true)))
        })
    };
    let rows: Vec<_> = sides.into_iter().flatten().collect();
    let revision_rows: Vec<_> = rows.iter().copied().filter(valid).collect();
    let old_id = before
        .and_then(|e| e.removal_cleanup_revision.as_ref())
        .map(|r| r.id.as_str());
    // Prefer the current-file side for concurrent unrelated generations.
    // A rollback of the chosen same generation still settles its own hold.
    let new_hold = revision_rows.iter().rev().copied().find(|e| {
        let r = e.removal_cleanup_revision.as_ref().unwrap();
        !r.rolled_back
            && (old_id != Some(r.id.as_str())
                || before.is_none_or(|old| old.removal_cleanup != Some(true)))
    });
    if let Some(held) = new_hold {
        let id = &held.removal_cleanup_revision.as_ref().unwrap().id;
        return revision_rows
            .iter()
            .rev()
            .copied()
            .find(|e| {
                e.removal_cleanup_revision
                    .as_ref()
                    .is_some_and(|r| r.id == *id && r.rolled_back)
            })
            .or(Some(held));
    }
    let rollback = revision_rows
        .iter()
        .rev()
        .copied()
        .find(|e| e.removal_cleanup_revision.as_ref().unwrap().rolled_back);
    // A no-revision false can clear an observed legacy hold, but cannot
    // erase a positive rollback receipt. Retaining that receipt grants no
    // ordinary cleanup authority and does not restore later readiness.
    // A new legacy true hold remains conservative evidence of new work.
    if rows.iter().any(|e| {
        e.removal_cleanup_revision.is_none()
            && ((e.removal_cleanup == Some(false) && rollback.is_none())
                || (before.is_none_or(|old| old.removal_cleanup != Some(true))
                    && e.removal_cleanup == Some(true)))
    }) {
        return None;
    }

    rollback
        .or_else(|| revision_rows.last().copied())
        .or_else(|| before.filter(valid))
}

pub(super) fn reconcile_removal_cleanup(
    result: &mut super::Store,
    base: &super::Store,
    ours: &super::Store,
    theirs: &super::Store,
) {
    fn owner<'a>(
        store: &'a super::Store,
        expected: &super::Registration,
    ) -> Option<&'a super::Registration> {
        store.registrations.iter().find(|old| {
            old.name == expected.name
                && old.agent_id == expected.agent_id
                && old.base_url == expected.base_url
                && old.target == expected.target
        })
    }
    fn same_entry(a: &Integration, b: &Integration) -> bool {
        a.id == b.id
            && a.provider == b.provider
            && a.workspace_id == b.workspace_id
            && a.path_glob == b.path_glob
    }
    for registration in &mut result.registrations {
        let before = owner(base, registration);
        let sides = [owner(ours, registration), owner(theirs, registration)];
        if let Some(entries) = registration.integrations.as_mut() {
            entries.retain(|entry| {
                let old = before.and_then(|r| {
                    r.integrations
                        .iter()
                        .flatten()
                        .find(|i| same_entry(i, entry))
                });
                // Do not resurrect a baseline entry deliberately retired by
                // either same-owner side; another owner's omissions say nothing.
                old.is_none()
                    || !sides.iter().flatten().any(|r| {
                        !r.integrations
                            .iter()
                            .flatten()
                            .any(|i| same_entry(i, entry))
                    })
            });
            for entry in entries.iter_mut() {
                let original = before.and_then(|r| {
                    r.integrations
                        .iter()
                        .flatten()
                        .find(|i| same_entry(i, entry))
                });
                let side_entries = sides.map(|r| {
                    r.and_then(|r| {
                        r.integrations
                            .iter()
                            .flatten()
                            .find(|i| same_entry(i, entry))
                    })
                });
                let revision = removal_revision_source(original, side_entries);
                let old = before
                    .and_then(|r| {
                        r.integrations
                            .iter()
                            .flatten()
                            .find(|i| same_entry(i, entry))
                    })
                    .and_then(|i| i.removal_cleanup);
                let markers: Vec<_> = sides
                    .iter()
                    .flatten()
                    .flat_map(|r| r.integrations.iter().flatten())
                    .filter(|i| same_entry(i, entry))
                    .filter_map(|i| i.removal_cleanup)
                    .collect();
                // Derive the FIELD independently of whole-row selection and
                // preserve_filters' legacy restoration. None is unknown, not
                // a changed false. A clear observed from a true baseline is
                // deliberate even if the other side only omitted the field.
                entry.removal_cleanup = if old == Some(true) && markers.contains(&false) {
                    Some(false)
                } else if markers.contains(&true) {
                    Some(true) // new true wins over an unobserved/stale false
                } else if markers.contains(&false) {
                    Some(false)
                } else {
                    old
                };
                if old == Some(true) && entry.removal_cleanup == Some(false) {
                    // Clearing an observed hold restores the clearing side's
                    // readiness too. A stale true/ready=false row selected for
                    // an unrelated edit cannot turn an active rollback into
                    // ordinary unsubscribe work. Known simultaneous clears
                    // keep the existing ours-first field conflict rule.
                    if let Some(cleared) = sides
                        .iter()
                        .flatten()
                        .flat_map(|r| r.integrations.iter().flatten())
                        .find(|i| same_entry(i, entry) && i.removal_cleanup == Some(false))
                    {
                        entry.ready = cleared.ready;
                    }
                }
                if let Some(source) = revision {
                    // A newly completed rollback restores its marker and
                    // readiness. An unchanged receipt is only lineage: it
                    // cannot replay those old values over explicit unsubscribe.
                    if original.and_then(|i| i.removal_cleanup_revision.as_ref())
                        != source.removal_cleanup_revision.as_ref()
                    {
                        entry.removal_cleanup = source.removal_cleanup;
                        entry.ready = source.ready;
                    } else if let Some(unsubscribed) =
                        side_entries.into_iter().flatten().find(|side| {
                            original.is_some_and(|before| before.ready != Some(false))
                                && side.removal_cleanup_revision.is_none()
                                && side.removal_cleanup == Some(false)
                                && side.ready == Some(false)
                        })
                    {
                        entry.removal_cleanup = unsubscribed.removal_cleanup;
                        entry.ready = unsubscribed.ready;
                    } else if original.is_some_and(|before| before.ready == Some(false)) {
                        // The receipt is unchanged lineage. A legacy writer's
                        // omitted revision and unchanged pending fields cannot
                        // beat the other side's observed setup completion,
                        // even if whole-row conflict selection picked it.
                        if let Some(completed) = side_entries.into_iter().flatten().find(|side| {
                            side.ready == Some(true)
                                && side.removal_cleanup == source.removal_cleanup
                        }) {
                            entry.ready = completed.ready;
                        }
                    }
                    entry.removal_cleanup_revision = source.removal_cleanup_revision.clone();
                    // Pending readiness under the same observed receipt is a
                    // new unsubscribe only when the common baseline was not
                    // already pending. Never replay an old false over a later
                    // completed setup. A pre-hold baseline is handled by the
                    // changed positive receipt above.
                    if original.is_some_and(|before| {
                        before.ready != Some(false)
                            && before.removal_cleanup_revision == source.removal_cleanup_revision
                    }) && source
                        .removal_cleanup_revision
                        .as_ref()
                        .is_some_and(|r| r.rolled_back)
                        && side_entries.into_iter().flatten().any(|side| {
                            side.removal_cleanup_revision == source.removal_cleanup_revision
                                && side.removal_cleanup == Some(false)
                                && side.ready == Some(false)
                        })
                    {
                        entry.removal_cleanup = Some(false);
                        entry.ready = Some(false);
                    }
                } else {
                    entry.removal_cleanup_revision = None;
                }
                // Explicit unsubscribe can clear an active hold without a
                // rollback receipt. Preserve its observed ready-to-pending
                // transition independently of whole-row selection, including
                // a handle whose baseline predates that hold. An already
                // pending baseline cannot replay old false over later ready;
                // a newly selected positive hold remains authoritative.
                if entry.removal_cleanup != Some(true)
                    && original.is_some_and(|before| before.ready != Some(false))
                    && side_entries.into_iter().flatten().any(|side| {
                        side.removal_cleanup == Some(false) && side.ready == Some(false)
                    })
                {
                    entry.removal_cleanup = Some(false);
                    entry.ready = Some(false);
                }
                // A delivered terminal event remains evidence for this same
                // live owner/entry when a hold starts or persists too. Legacy
                // omission is not cancellation; entry retirement above wins.
                if [before, sides[0], sides[1]]
                    .into_iter()
                    .flatten()
                    .flat_map(|r| r.integrations.iter().flatten())
                    .any(|i| same_entry(i, entry) && i.terminal == Some(true))
                {
                    entry.terminal = Some(true);
                }
                // Retaining unfinished removal provenance must also retain
                // its existing admission hold, even if a stale row was ready.
                if entry.removal_cleanup == Some(true) {
                    entry.ready = Some(false);
                }
            }
            if entries.is_empty() {
                registration.integrations = None;
            }
        }
    }
}

#[cfg(test)]
mod removal_marker_concurrency_tests {
    use super::super::{Registration, Store, StoreHandle};
    use super::*;
    #[test]
    fn n6_removal_marker_survives_stale_metadata_but_explicit_clear_and_retirement_work() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("store.json");
        let mut owner:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","target":{"kind":"codex","id":"session"},"baseURL":"https://relay.test","registeredAt":"2026-12-03T00:00:00Z"})).unwrap();
        let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
        entry.ready = Some(true);
        owner.integrations = Some(vec![entry]);
        let first = StoreHandle::open(path.clone(), "fixture");
        first
            .update_current(|s| s.registrations.push(owner))
            .unwrap();
        let stale = StoreHandle::open(path.clone(), "fixture");
        first
            .update_current(|s| {
                let e = &mut s.registrations[0].integrations.as_mut().unwrap()[0];
                e.ready = Some(false);
                e.removal_cleanup = Some(true);
            })
            .unwrap();
        stale
            .update(|s| s.registrations[0].title = "unrelated stale title".into())
            .unwrap();
        let reopened = StoreHandle::open(path.clone(), "fixture");
        let marked = reopened.read(Clone::clone);
        assert_eq!(
            marked.registrations[0].integrations.as_ref().unwrap()[0].removal_cleanup,
            Some(true)
        );
        assert_eq!(
            marked.registrations[0].integrations.as_ref().unwrap()[0].ready,
            Some(false),
            "stale ready=true cannot reopen a retained removal filter"
        );
        assert_eq!(marked.registrations[0].title, "unrelated stale title");
        reopened
            .update_current(|s| {
                s.registrations[0].integrations.as_mut().unwrap()[0].removal_cleanup = Some(false)
            })
            .unwrap();
        assert_eq!(
            StoreHandle::open(path.clone(), "fixture").read(|s| s.registrations[0]
                .integrations
                .as_ref()
                .unwrap()[0]
                .removal_cleanup),
            Some(false)
        );
        let mut retired = marked.clone();
        retired.registrations[0].integrations = None;
        let mut edited = marked.clone();
        edited.registrations[0].title = "late title".into();
        for reverse in [false, true] {
            let merged = if reverse {
                Store::merged(&marked, &edited, &retired)
            } else {
                Store::merged(&marked, &retired, &edited)
            };
            assert!(merged.registrations[0].integrations.is_none());
        }
    }
}

#[cfg(test)]
mod removal_marker_observed_clear_tests {
    use super::super::{Registration, Store};
    use super::*;
    #[test]
    fn n6_observed_removal_clear_survives_legacy_omission_in_both_merge_orientations() {
        for baseline in [false, true] {
            for path in ["ours-fast", "theirs-fast", "full"] {
                let mut owner:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","target":{"kind":"codex","id":"session"},"baseURL":"https://relay.test","registeredAt":"2026-12-03T00:00:00Z"})).unwrap();
                let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
                entry.ready = Some(false);
                entry.removal_cleanup = Some(baseline);
                owner.integrations = Some(vec![entry]);
                let mut base = Store::default();
                base.registrations.push(owner);
                let mut omitted = base.clone();
                let mut changed = base.clone();
                changed.registrations[0].integrations.as_mut().unwrap()[0].removal_cleanup =
                    Some(!baseline);
                if path == "full" {
                    omitted.registrations[0].integrations.as_mut().unwrap()[0].removal_cleanup =
                        None;
                    omitted.registrations[0].title = "legacy unrelated title edit".into();
                }
                for reverse in [false, true] {
                    let merged = if reverse {
                        Store::merged(&base, &changed, &omitted)
                    } else {
                        Store::merged(&base, &omitted, &changed)
                    };
                    assert_eq!(
                        merged.registrations[0].integrations.as_ref().unwrap()[0].removal_cleanup,
                        Some(!baseline),
                        "baseline={baseline}/{path}/{reverse}"
                    );
                    if path == "full" {
                        assert_eq!(merged.registrations[0].title,
                        if reverse {base.registrations[0].title.as_str()} else {"legacy unrelated title edit"},
                        "unrelated whole-row metadata keeps existing ours-wins conflict semantics");
                    }
                }
            }
        }
        // Explicit clear from true remains false when the other known side
        // still reports unchanged true. Conversely a fresh true from false
        // cannot be erased by stale false plus unrelated metadata.
        let mut owner:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","target":{"kind":"codex","id":"session"},"baseURL":"https://relay.test","registeredAt":"2026-12-03T00:00:00Z"})).unwrap();
        for baseline in [false, true] {
            let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
            entry.removal_cleanup = Some(baseline);
            owner.integrations = Some(vec![entry]);
            let mut base = Store::default();
            base.registrations.push(owner.clone());
            let mut stale = base.clone();
            stale.registrations[0].title = "other metadata".into();
            let mut changed = base.clone();
            changed.registrations[0].integrations.as_mut().unwrap()[0].removal_cleanup =
                Some(!baseline);
            for reverse in [false, true] {
                let merged = if reverse {
                    Store::merged(&base, &changed, &stale)
                } else {
                    Store::merged(&base, &stale, &changed)
                };
                assert_eq!(
                    merged.registrations[0].integrations.as_ref().unwrap()[0].removal_cleanup,
                    Some(!baseline)
                );
            }
        }
    }
}

#[cfg(test)]
mod removal_marker_decode_tests {
    use super::super::{Registration, Store, StoreHandle};
    use super::*;
    #[test]
    fn n6_loaded_known_removal_marker_keeps_admission_hold_without_changing_ordinary_or_unknown_entries(
    ) {
        for marker in [None, Some(false), Some(true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("store.json");
            let mut owner:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","target":{"kind":"codex","id":"session"},"baseURL":"https://relay.test","registeredAt":"2026-12-03T00:00:00Z"})).unwrap();
            let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
            entry.removal_cleanup = marker;
            entry.ready = Some(true);
            owner.integrations = Some(vec![entry]);
            let mut raw = Store::default();
            raw.registrations.push(owner);
            std::fs::write(&path, raw.encode()).unwrap();
            let handle = StoreHandle::open(path, "fixture");
            handle.read(|s| {
                let e = &s.registrations[0].integrations.as_ref().unwrap()[0];
                assert_eq!(e.removal_cleanup, marker);
                assert_eq!(e.ready, Some(marker != Some(true)));
            });
        }
    }
}

#[cfg(test)]
mod n10_restored_readiness_tests {
    use super::super::{Registration, Store, StoreHandle};
    use super::*;
    #[test]
    fn n10_observed_cleanup_clear_carries_readiness_past_actual_stale_handle_save() {
        for ready in [false, true] {
            for terminal in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("store.json");
                let first = StoreHandle::open(path.clone(), "fixture");
                let mut row:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","baseURL":"https://relay.test","target":{"kind":"codex","id":"session"},"registeredAt":"2026-12-03T00:00:00Z"})).unwrap();
                let mut e = Integration::new("github", "owner/repo", "rw_fixture");
                e.ready = Some(false);
                e.removal_cleanup = Some(true);
                row.integrations = Some(vec![e]);
                first.update_current(|s| s.registrations.push(row)).unwrap();
                let stale = StoreHandle::open(path.clone(), "fixture");
                let base = stale.read(Clone::clone);
                first
                    .update_current(|s| {
                        let e = &mut s.registrations[0].integrations.as_mut().unwrap()[0];
                        e.removal_cleanup = Some(false);
                        e.ready = Some(ready);
                    })
                    .unwrap();
                let cleared = first.read(Clone::clone);
                stale
                    .update(|s| {
                        s.registrations[0].title = "stale metadata".into();
                        if terminal {
                            s.registrations[0].integrations.as_mut().unwrap()[0].terminal =
                                Some(true);
                        }
                    })
                    .unwrap();
                let after = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
                let e = &after.registrations[0].integrations.as_ref().unwrap()[0];
                assert_eq!(e.removal_cleanup, Some(false));
                assert_eq!(e.ready, Some(ready));
                assert_eq!(e.terminal, terminal.then_some(true));
                assert_eq!(after.registrations[0].title, "stale metadata");
                let mut stale_row = base.clone();
                stale_row.registrations[0].title = "other side".into();
                if terminal {
                    stale_row.registrations[0].integrations.as_mut().unwrap()[0].terminal =
                        Some(true);
                }
                for fast in [false, true] {
                    for reverse in [false, true] {
                        let unchanged = base.clone();
                        let other = if fast { &unchanged } else { &stale_row };
                        let merged = if reverse {
                            Store::merged(&base, &cleared, other)
                        } else {
                            Store::merged(&base, other, &cleared)
                        };
                        let e = &merged.registrations[0].integrations.as_ref().unwrap()[0];
                        assert_eq!((e.removal_cleanup, e.ready), (Some(false), Some(ready)));
                        if terminal && !fast {
                            assert_eq!(e.terminal, Some(true));
                        }
                        let mut retired = cleared.clone();
                        retired.registrations[0].integrations = None;
                        assert!(Store::merged(&base, &retired, other).registrations[0]
                            .integrations
                            .is_none());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod retained_terminal_hold_tests {
    use super::super::{Registration, Store, StoreHandle};
    use super::*;

    #[test]
    fn recorded_terminal_survives_starting_or_retaining_removal_hold_until_entry_retirement() {
        for initially_held in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("store.json");
            let first = StoreHandle::open(path.clone(), "fixture");
            let mut row: Registration = serde_json::from_value(serde_json::json!({
                "name":"worker","agentID":"owner","baseURL":"https://relay.test",
                "target":{"kind":"codex","id":"session"},"registeredAt":"2026-12-03T00:00:00Z"
            }))
            .unwrap();
            let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
            entry.ready = Some(!initially_held);
            entry.removal_cleanup = Some(initially_held);
            row.integrations = Some(vec![entry]);
            first.update_current(|s| s.registrations.push(row)).unwrap();
            let stale = StoreHandle::open(path.clone(), "fixture");
            let base = stale.read(Clone::clone);
            first
                .update_current(|s| {
                    s.registrations[0].integrations.as_mut().unwrap()[0].terminal = Some(true)
                })
                .unwrap();
            let terminal = first.read(Clone::clone);
            stale
                .update(|s| {
                    s.registrations[0].title = "concurrent removal metadata".into();
                    let entry = &mut s.registrations[0].integrations.as_mut().unwrap()[0];
                    entry.ready = Some(false);
                    entry.removal_cleanup = Some(true);
                })
                .unwrap();
            let reopened = StoreHandle::open(path, "fixture").read(Clone::clone);
            let result = &reopened.registrations[0].integrations.as_ref().unwrap()[0];
            assert_eq!(
                (result.terminal, result.ready, result.removal_cleanup),
                (Some(true), Some(false), Some(true)),
                "actual stale-handle hold retains terminal evidence"
            );
            let mut held = base.clone();
            held.registrations[0].title = "full merge removal side".into();
            held.registrations[0].integrations.as_mut().unwrap()[0].removal_cleanup = Some(true);
            held.registrations[0].integrations.as_mut().unwrap()[0].ready = Some(false);
            for fast in [false, true] {
                for reverse in [false, true] {
                    let mut before = base.clone();
                    let (ours, theirs) = if fast {
                        // Exact baseline on one side exercises an early clone;
                        // known terminal baseline cannot be erased by omission.
                        before.registrations[0].integrations.as_mut().unwrap()[0].terminal =
                            Some(true);
                        (before.clone(), held.clone())
                    } else {
                        (terminal.clone(), held.clone())
                    };
                    let merge = |a: &Store, b: &Store| {
                        if reverse {
                            Store::merged(&before, b, a)
                        } else {
                            Store::merged(&before, a, b)
                        }
                    };
                    let merged = merge(&ours, &theirs);
                    let entry = &merged.registrations[0].integrations.as_ref().unwrap()[0];
                    assert_eq!(
                        (entry.terminal, entry.ready, entry.removal_cleanup),
                        (Some(true), Some(false), Some(true)),
                        "held={initially_held}/fast={fast}/reverse={reverse}"
                    );
                    let mut retired = ours.clone();
                    retired.registrations[0].integrations = None;
                    assert!(
                        merge(&retired, &theirs).registrations[0]
                            .integrations
                            .is_none(),
                        "retirement must not restore the entry"
                    );
                }
            }
            for changed in ["owner", "target", "workspace", "entry"] {
                let mut foreign = held.clone();
                match changed {
                    "owner" => foreign.registrations[0].agent_id = "other-owner".into(),
                    "target" => foreign.registrations[0].target.id = "other-target".into(),
                    "workspace" => {
                        foreign.registrations[0].integrations.as_mut().unwrap()[0].workspace_id =
                            "rw_other".into()
                    }
                    _ => {
                        foreign.registrations[0].integrations.as_mut().unwrap()[0].id =
                            "other-entry".into()
                    }
                }
                // The chosen current row must not borrow another owner's or
                // integration's terminal fact merely because names collide.
                let merged = Store::merged(&base, &foreign, &terminal);
                let actual = &merged.registrations[0].integrations.as_ref().unwrap()[0];
                assert_ne!(
                    actual.terminal,
                    Some(true),
                    "{changed}: no cross-scope terminal inheritance"
                );
            }
        }
    }
}

#[cfg(test)]
mod n35_rollback_receipt_merge_tests {
    use super::super::{Registration, Store, StoreHandle};
    use super::*;

    fn original(marker: Option<bool>) -> Store {
        let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
        entry.ready = Some(true);
        entry.removal_cleanup = marker;
        let mut owner: Registration = serde_json::from_value(serde_json::json!({
            "name":"worker","agentID":"owner","baseURL":"https://relay.test",
            "target":{"kind":"codex","id":"session"},
            "registeredAt":"2026-12-04T00:00:00Z","machinePrefix":"fixture"
        }))
        .unwrap();
        owner.integrations = Some(vec![entry]);
        let mut store = Store::default();
        store.add(owner, crate::relay::workspace::Secret::new("at_fixture"));
        store
    }
    fn entry(store: &Store) -> &Integration {
        &store.registrations[0].integrations.as_ref().unwrap()[0]
    }
    fn entry_mut(store: &mut Store) -> &mut Integration {
        &mut store.registrations[0].integrations.as_mut().unwrap()[0]
    }

    #[test]
    fn n35_stale_ordinary_save_preserves_rollback_before_another_stale_hold() {
        for marker in [None, Some(false)] {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("store.json");
            let current = StoreHandle::open(path.clone(), "fixture");
            let initial = original(marker);
            current.update_current(|s| *s = initial.clone()).unwrap();
            let ordinary = StoreHandle::open(path.clone(), "fixture");
            current
                .update_current(|s| entry_mut(s).hold_for_removal())
                .unwrap();
            let stale_held = StoreHandle::open(path.clone(), "fixture");
            let held = current.read(Clone::clone);
            let restored = entry(&held).rolled_back_to(entry(&initial));
            let receipt = restored.removal_cleanup_revision.clone().unwrap();
            assert_eq!(
                receipt.id,
                entry(&held).removal_cleanup_revision.as_ref().unwrap().id
            );
            assert!(receipt.rolled_back);
            current
                .update_current(|s| *entry_mut(s) = restored.clone())
                .unwrap();
            ordinary
                .update(|s| s.registrations[0].title = "stale ordinary title".into())
                .unwrap();
            let saved = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
            assert_eq!(
                entry(&saved),
                &restored,
                "ordinary omission cannot erase rollback receipt"
            );
            assert_eq!(saved.tokens, initial.tokens);
            stale_held
                .update(|s| s.registrations[0].title = "later stale held title".into())
                .unwrap();
            let final_store = StoreHandle::open(path, "fixture").read(Clone::clone);
            assert_eq!(
                entry(&final_store),
                &restored,
                "same old hold cannot resurrect after ordinary metadata save"
            );
            assert_eq!(final_store.tokens, initial.tokens);
        }
    }

    #[test]
    fn n35_rollback_lineage_and_later_readiness_remain_distinct_in_both_merge_orders() {
        for marker in [None, Some(false)] {
            let initial = original(marker);
            let mut held = initial.clone();
            entry_mut(&mut held).hold_for_removal();
            let mut rolled = held.clone();
            *entry_mut(&mut rolled) = entry(&held).rolled_back_to(entry(&initial));
            let receipt = entry(&rolled).removal_cleanup_revision.clone().unwrap();
            for full in [false, true] {
                for reverse in [false, true] {
                    // A stale ordinary false/unknown row is not rollback cancellation.
                    let mut ordinary = initial.clone();
                    let mut rollback = rolled.clone();
                    if full {
                        ordinary.registrations[0].title = "ordinary changed".into();
                        rollback.show_relay_messages = Some(false);
                    }
                    let merge = |base: &Store, a: &Store, b: &Store| {
                        if reverse {
                            Store::merged(base, b, a)
                        } else {
                            Store::merged(base, a, b)
                        }
                    };
                    let saved = merge(&initial, &ordinary, &rollback);
                    assert_eq!(
                        entry(&saved),
                        entry(&rolled),
                        "full={full}/reverse={reverse}: positive receipt survives"
                    );
                    let mut stale = held.clone();
                    stale.registrations[0].title = "stale hold".into();
                    let settled = merge(&held, &stale, &saved);
                    assert_eq!(entry(&settled), entry(&rolled));

                    for was_ready in [false, true] {
                        let mut before = rolled.clone();
                        entry_mut(&mut before).ready = Some(was_ready);
                        let mut edited = before.clone();
                        entry_mut(&mut edited).ready = Some(!was_ready);
                        let mut other = before.clone();
                        if full {
                            edited.allow_self_registration = Some(false);
                            other.show_relay_messages = Some(false);
                        }
                        let changed = merge(&before, &edited, &other);
                        let mut expected = entry(&before).clone();
                        expected.ready = Some(!was_ready);
                        assert_eq!(entry(&changed), &expected,
                            "unchanged receipt cannot replay readiness full={full}/reverse={reverse}/ready={was_ready}");
                    }
                    let mut later_hold = rolled.clone();
                    entry_mut(&mut later_hold).hold_for_removal();
                    assert_ne!(
                        entry(&later_hold)
                            .removal_cleanup_revision
                            .as_ref()
                            .unwrap()
                            .id,
                        receipt.id
                    );
                    let later = merge(&held, &rolled, &later_hold);
                    assert_eq!(
                        entry(&later),
                        entry(&later_hold),
                        "old rollback never clears a later hold"
                    );
                    let mut retired = held.clone();
                    retired.registrations[0].integrations = None;
                    assert!(merge(&held, &retired, &rolled).registrations[0]
                        .integrations
                        .is_none());
                }
            }
        }
        // Existing explicit legacy false clear remains supported without a
        // competing positive rollback receipt; its readiness is preserved.
        let mut before = original(Some(true));
        entry_mut(&mut before).ready = Some(false);
        let mut cleared = before.clone();
        entry_mut(&mut cleared).removal_cleanup = Some(false);
        entry_mut(&mut cleared).ready = Some(true);
        for reverse in [false, true] {
            let merged = if reverse {
                Store::merged(&before, &before, &cleared)
            } else {
                Store::merged(&before, &cleared, &before)
            };
            assert_eq!(entry(&merged), entry(&cleared));
        }
    }

    #[test]
    fn n36_unchanged_rollback_receipt_cannot_erase_explicit_unsubscribe() {
        for marker in [None, Some(false)] {
            let initial = original(marker);
            let mut held = initial.clone();
            entry_mut(&mut held).hold_for_removal();
            let mut rolled = held.clone();
            *entry_mut(&mut rolled) = entry(&held).rolled_back_to(entry(&initial));
            let receipt = entry(&rolled).removal_cleanup_revision.clone();
            for reverse in [false, true] {
                for full in [false, true] {
                    let mut stale = rolled.clone();
                    let mut unsubscribed = rolled.clone();
                    entry_mut(&mut unsubscribed).removal_cleanup = Some(false);
                    entry_mut(&mut unsubscribed).ready = Some(false);
                    entry_mut(&mut unsubscribed).removal_cleanup_revision = None;
                    if full {
                        stale.registrations[0].title = "unrelated stale title".into();
                        unsubscribed.show_relay_messages = Some(false);
                    }
                    let saved = if reverse {
                        Store::merged(&rolled, &unsubscribed, &stale)
                    } else {
                        Store::merged(&rolled, &stale, &unsubscribed)
                    };
                    let mut expected = entry(&unsubscribed).clone();
                    expected.removal_cleanup_revision = receipt.clone();
                    assert_eq!(entry(&saved), &expected, "{marker:?}/{reverse}/{full}: current unsubscribe and old lineage are independent");
                    assert_eq!(saved.tokens, rolled.tokens);
                    // The retained receipt still suppresses the original hold.
                    let replayed = Store::merged(&held, &held, &saved);
                    assert_eq!(entry(&replayed), &expected);
                    // A genuinely new removal hold has distinct positive lineage.
                    let mut next = saved.clone();
                    entry_mut(&mut next).hold_for_removal();
                    assert_ne!(entry(&next).removal_cleanup_revision, receipt);
                    let next_saved = Store::merged(&saved, &stale, &next);
                    assert_eq!(entry(&next_saved), entry(&next));
                }
            }
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("store.json");
            let current = StoreHandle::open(path.clone(), "fixture");
            current.update_current(|s| *s = rolled.clone()).unwrap();
            let stale = StoreHandle::open(path.clone(), "fixture");
            current
                .update_current(|s| {
                    let entry = entry_mut(s);
                    entry.ready = Some(false);
                    entry.removal_cleanup = Some(false);
                    entry.removal_cleanup_revision = None;
                })
                .unwrap();
            stale
                .update(|s| s.registrations[0].title = "real stale unrelated save".into())
                .unwrap();
            let saved = StoreHandle::open(path, "fixture").read(Clone::clone);
            let mut expected = entry(&rolled).clone();
            expected.ready = Some(false);
            expected.removal_cleanup = Some(false);
            assert_eq!(
                entry(&saved),
                &expected,
                "actual independent stale save keeps retry admission and rollback history"
            );
        }
    }
    #[test]
    fn explicit_unsubscribe_keeps_rollback_lineage_against_a_pre_hold_stale_writer() {
        for marker in [None, Some(false)] {
            for before_hold in [false, true] {
                let initial = original(marker);
                let home = tempfile::tempdir().unwrap();
                let path = home.path().join("store.json");
                let current = StoreHandle::open(path.clone(), "fixture");
                current.update_current(|s| *s = initial.clone()).unwrap();
                let old = before_hold.then(|| StoreHandle::open(path.clone(), "fixture"));
                let held = current
                    .update_current(|s| {
                        entry_mut(s).hold_for_removal();
                        s.clone()
                    })
                    .unwrap();
                current
                    .update_current(|s| {
                        *entry_mut(s) = entry(&held).rolled_back_to(entry(&initial));
                    })
                    .unwrap();
                let stale = old.unwrap_or_else(|| StoreHandle::open(path.clone(), "fixture"));
                current
                    .update_current(|s| entry_mut(s).begin_unsubscribe())
                    .unwrap();
                let pending = current.read(Clone::clone);
                assert!(
                    entry(&pending)
                        .removal_cleanup_revision
                        .as_ref()
                        .unwrap()
                        .rolled_back
                );
                stale
                    .update(|s| s.registrations[0].title = "pre-hold stale title".into())
                    .unwrap();
                let saved = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
                assert_eq!(
                    entry(&saved),
                    entry(&pending),
                    "stale whole-row metadata cannot reactivate explicit unsubscribe"
                );
                let mut next = saved.clone();
                entry_mut(&mut next).hold_for_removal();
                for reverse in [false, true] {
                    let merged = if reverse {
                        Store::merged(&saved, &next, &pending)
                    } else {
                        Store::merged(&saved, &pending, &next)
                    };
                    assert_eq!(entry(&merged), entry(&next), "genuinely newer hold wins");
                }
            }
        }
    }

    #[test]
    fn n45_active_hold_unsubscribe_survives_a_pre_hold_metadata_save() {
        for marker in [None, Some(false)] {
            for rollback_first in [false, true] {
                let initial = original(marker);
                let mut held = initial.clone();
                entry_mut(&mut held).hold_for_removal();
                let mut pending = held.clone();
                if rollback_first {
                    *entry_mut(&mut pending) = entry(&held).rolled_back_to(entry(&initial));
                }
                entry_mut(&mut pending).begin_unsubscribe();
                assert_eq!(entry(&pending).ready, Some(false));
                assert_eq!(entry(&pending).removal_cleanup, Some(false));
                assert_eq!(
                    entry(&pending).removal_cleanup_revision.is_some(),
                    rollback_first
                );
                for full in [false, true] {
                    for reverse in [false, true] {
                        let mut stale = initial.clone();
                        let mut current = pending.clone();
                        if full {
                            stale.registrations[0].title = "pre-hold stale title".into();
                            current.show_relay_messages = Some(false);
                        }
                        let saved = if reverse {
                            Store::merged(&initial, &current, &stale)
                        } else {
                            Store::merged(&initial, &stale, &current)
                        };
                        assert_eq!(entry(&saved), entry(&pending), "{marker:?}/{rollback_first}/{full}/{reverse}: explicit pending transition wins old whole-row readiness");
                        assert_eq!(saved.tokens, initial.tokens);
                        let mut next = saved.clone();
                        entry_mut(&mut next).hold_for_removal();
                        let later = if reverse {
                            Store::merged(&saved, &next, &saved)
                        } else {
                            Store::merged(&saved, &saved, &next)
                        };
                        assert_eq!(
                            entry(&later),
                            entry(&next),
                            "a distinct later positive hold remains authoritative"
                        );
                        let mut ready = saved.clone();
                        entry_mut(&mut ready).ready = Some(true);
                        let completed = if reverse {
                            Store::merged(&saved, &ready, &saved)
                        } else {
                            Store::merged(&saved, &saved, &ready)
                        };
                        assert_eq!(
                            entry(&completed),
                            entry(&ready),
                            "an unchanged pending baseline is not a new unsubscribe"
                        );
                    }
                }
                let home = tempfile::tempdir().unwrap();
                let path = home.path().join("store.json");
                let current = StoreHandle::open(path.clone(), "fixture");
                current.update_current(|s| *s = initial.clone()).unwrap();
                let stale = StoreHandle::open(path.clone(), "fixture");
                let actual_hold = current
                    .update_current(|s| {
                        entry_mut(s).hold_for_removal();
                        s.clone()
                    })
                    .unwrap();
                current
                    .update_current(|s| {
                        if rollback_first {
                            *entry_mut(s) = entry(&actual_hold).rolled_back_to(entry(&initial));
                        }
                        entry_mut(s).begin_unsubscribe();
                    })
                    .unwrap();
                let expected = current.read(Clone::clone);
                stale
                    .update(|s| s.registrations[0].title = "actual pre-hold metadata save".into())
                    .unwrap();
                let reopened = StoreHandle::open(path, "fixture").read(Clone::clone);
                assert_eq!(entry(&reopened), entry(&expected), "{marker:?}/{rollback_first}: actual two-handle save/reopen preserves pending resources and exact lineage");
                assert_eq!(reopened.tokens, expected.tokens);
                assert_eq!(
                    reopened.registrations[0].title,
                    "actual pre-hold metadata save"
                );
            }
        }
    }

    #[test]
    fn n47_omitted_rollback_lineage_does_not_replay_unchanged_pending_readiness() {
        for marker in [None, Some(false)] {
            let initial = original(marker);
            let mut held = initial.clone();
            entry_mut(&mut held).hold_for_removal();
            let mut rolled = held.clone();
            *entry_mut(&mut rolled) = entry(&held).rolled_back_to(entry(&initial));
            for was_ready in [false, true] {
                let mut baseline = rolled.clone();
                entry_mut(&mut baseline).removal_cleanup = Some(false);
                entry_mut(&mut baseline).ready = Some(was_ready);
                for full in [false, true] {
                    for reverse in [false, true] {
                        let mut changed = baseline.clone();
                        entry_mut(&mut changed).ready = Some(!was_ready);
                        if was_ready {
                            // Explicit unsubscribe can come from a writer
                            // that did not preserve the rollback receipt.
                            entry_mut(&mut changed).removal_cleanup_revision = None;
                        }
                        let mut stale = baseline.clone();
                        if !was_ready {
                            entry_mut(&mut stale).removal_cleanup_revision = None;
                        }
                        if full {
                            stale.registrations[0].title = "stale metadata without receipt".into();
                            changed.show_relay_messages = Some(false);
                        }
                        let saved = if reverse {
                            Store::merged(&baseline, &changed, &stale)
                        } else {
                            Store::merged(&baseline, &stale, &changed)
                        };
                        let mut expected = entry(&changed).clone();
                        expected.removal_cleanup_revision =
                            entry(&baseline).removal_cleanup_revision.clone();
                        assert_eq!(entry(&saved), &expected,
                            "{marker:?}/{was_ready}/{full}/{reverse}: only a changed pending transition may suppress setup completion");
                        assert_eq!(saved.tokens, baseline.tokens);
                        let mut next = saved.clone();
                        entry_mut(&mut next).hold_for_removal();
                        let later = if reverse {
                            Store::merged(&saved, &next, &stale)
                        } else {
                            Store::merged(&saved, &stale, &next)
                        };
                        assert_eq!(
                            entry(&later),
                            entry(&next),
                            "a distinct later hold remains authoritative"
                        );
                    }
                }
            }
            let mut pending = rolled.clone();
            entry_mut(&mut pending).removal_cleanup = Some(false);
            entry_mut(&mut pending).ready = Some(false);
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("store.json");
            let current = StoreHandle::open(path.clone(), "fixture");
            current.update_current(|s| *s = pending.clone()).unwrap();
            let stale = StoreHandle::open(path.clone(), "fixture");
            current
                .update_current(|s| entry_mut(s).ready = Some(true))
                .unwrap();
            let completed = current.read(Clone::clone);
            stale
                .update(|s| {
                    entry_mut(s).removal_cleanup_revision = None;
                    s.registrations[0].title = "actual old writer omitted receipt".into();
                })
                .unwrap();
            let reopened = StoreHandle::open(path, "fixture").read(Clone::clone);
            assert_eq!(
                entry(&reopened),
                entry(&completed),
                "actual stale handle omission cannot undo completed setup"
            );
            assert_eq!(reopened.tokens, completed.tokens);
        }
    }
}
