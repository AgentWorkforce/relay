//! Local consent for Relaycast deliveries into Claude Code terminal sessions.
//!
//! Claude Code's `crossSessionInbound` is login-wide. This policy sits one
//! layer earlier, before Agent Relay writes to a particular session's inbox:
//! a person may require known senders, put one session in Ask first, and
//! approve or dismiss individual held deliveries.
//!
//! An organization's workspace policy may hold messages too
//! (`delivery.inbound_default: "hold"`, locked): then a message from a
//! sender who is not one of the organization's admins (`admin_senders`, by
//! name or address) is held in **every** harness, not only Claude Code's,
//! and an admin's message always delivers. The person still approves or
//! dismisses each held message, but cannot allow a sender for good while the
//! rule applies; exceptions made before it stay saved and apply again once
//! it is lifted. The rule is the account's, kept in memory and given again
//! on every policy apply (`Core::apply_settings_policy`).

use crate::relay::delivery::policy::Delivery;
use crate::relay::store::{Registration, SessionKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

mod decision;
mod storage;

use storage::{
    held_entry, load_saved, remove_delivery_id, save_saved, trim, trim_decision_agents, trim_held,
    Saved, FILE, KEPT_DECISIONS,
};
#[cfg(test)]
use storage::{Held, KEPT_HELD};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "reason", rename_all = "snake_case")]
pub enum PriorOutcome {
    Delivered,
    InDoubt,
    Refused(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Deliver,
    Hold,
    Dismiss,
    /// Injection already completed, but its main-store marker was not made
    /// durable. Restore that marker without putting the message in the
    /// session again.
    Handled(PriorOutcome),
    /// The push frame omitted the canonical sender address. Read the queue,
    /// whose complete record carries it, before applying sender policy.
    ReadQueue,
}

/// The refusal of a persistent sender exception while the organization
/// holds messages.
pub const ORGANIZATION_HOLD_REFUSAL: &str =
    "Your organization holds messages from senders who are not its admins, so a sender cannot be allowed for good. Approve each message instead.";

/// Why the organization held a message, as its delivery record says.
pub const ORGANIZATION_HOLD_REASON: &str =
    "Held by your organization: the sender is not one of its admins. Waiting for your approval in Agent Relay.";

/// The policy file is installation-local and contains no credentials.
pub struct ClaudeDeliveryPolicy {
    path: PathBuf,
    saved: Mutex<Saved>,
    /// The organization's admins, by name and address, while it holds every
    /// other sender's messages; `None` when it does not.
    organization: Mutex<Option<BTreeSet<String>>>,
    /// Counts changes to the organization's hold and the saved policy, so a
    /// delivery decided before a blocking step can tell it still stands.
    epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Each (organization holds, person restricts) state after a change, for
    /// tests of the order changes are made in.
    #[cfg(test)]
    pub(crate) states: Mutex<Vec<(bool, bool)>>,
}

/// [`ClaudeDeliveryPolicy::hold_epoch`]: the policy as it stood once.
#[derive(Clone, Debug)]
pub struct HoldEpoch {
    seen: u64,
    counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl HoldEpoch {
    /// Whether neither the organization's hold nor the saved policy has
    /// changed since: a change of either may hold what was let through.
    pub fn unchanged(&self) -> bool {
        self.counter.load(std::sync::atomic::Ordering::SeqCst) == self.seen
    }
}

impl ClaudeDeliveryPolicy {
    pub fn open(app_data_dir: &Path) -> Self {
        let path = app_data_dir.join(FILE);
        let saved = load_saved(&path);
        Self {
            path,
            saved: Mutex::new(saved),
            organization: Mutex::new(None),
            epoch: Default::default(),
            #[cfg(test)]
            states: Mutex::new(Vec::new()),
        }
    }

    #[cfg(test)]
    fn note_state(&self) {
        let state = (self.organization_holds(), self.restricted());
        self.states.lock().unwrap().push(state);
    }

    /// Sets the organization's hold: `Some(admins)` holds every message from
    /// a sender not among `admins` (names or addresses), in every harness;
    /// `None` lifts it. Answers whether it changed.
    pub fn set_organization_hold(&self, admins: Option<BTreeSet<String>>) -> bool {
        let mut current = self.organization.lock().unwrap_or_else(|p| p.into_inner());
        if *current == admins {
            return false;
        }
        *current = admins;
        drop(current);
        self.bump();
        #[cfg(test)]
        self.note_state();
        true
    }

    /// Whether the organization holds non-admin senders' messages now.
    pub fn organization_holds(&self) -> bool {
        self.organization
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// Whether an injection's outcome into `registration` is recorded here
    /// (`consume`) until the main store has it, so a failed main-store write
    /// never injects it twice: always for Claude Code, and for any harness
    /// while the organization holds messages or the person approved this one.
    pub fn records_outcome(&self, registration: &Registration, id: &str) -> bool {
        registration.target.kind == SessionKind::ClaudeTerminal
            || self.organization_holds()
            || self
                .saved
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .approved
                .contains(id)
    }

    /// The person's own restriction (known senders only).
    pub fn restricted(&self) -> bool {
        self.saved
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .restricted
    }

    fn save(&self, saved: &Saved) -> Result<(), String> {
        save_saved(&self.path, saved)
    }

    fn bump(&self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// The policy as it stands now, to check later that nothing changed: a
    /// hold that began in between holds what was decided before it.
    pub fn hold_epoch(&self) -> HoldEpoch {
        HoldEpoch {
            seen: self.epoch.load(std::sync::atomic::Ordering::SeqCst),
            counter: self.epoch.clone(),
        }
    }

    fn change<T>(&self, body: impl FnOnce(&mut Saved) -> T) -> Result<T, String> {
        self.bump();
        let mut saved = self.saved.lock().unwrap_or_else(|p| p.into_inner());
        let before = saved.clone();
        let answer = body(&mut saved);
        if let Err(error) = self.save(&saved) {
            *saved = before;
            return Err(error);
        }
        Ok(answer)
    }

    /// Selects the current Relaycast workspace without ever persisting its
    /// credential. Workspace-bound approvals and exceptions are discarded
    /// on a change; the top-level restriction preference remains local to
    /// this installation.
    pub fn use_workspace(&self, workspace: &str) -> Result<bool, String> {
        let mut saved = self.saved.lock().unwrap_or_else(|p| p.into_inner());
        if saved.workspace.as_deref() == Some(workspace) {
            return Ok(false);
        }
        let restricted = saved.restricted;
        // Delivery outcomes are an installation-local at-most-once journal,
        // not a consent preference. Keep them while workspace-specific
        // allowlists, session choices and visible holds are reset.
        let consumed = std::mem::take(&mut saved.consumed);
        let mut decision_agents = std::mem::take(&mut saved.decision_agents);
        decision_agents.retain(|id, _| consumed.contains_key(id));
        *saved = Saved {
            workspace: Some(workspace.to_string()),
            restricted,
            consumed,
            decision_agents,
            ..Saved::default()
        };
        // Keep the fail-closed reset in memory even if persistence is
        // temporarily unavailable. A later policy change saves it again.
        self.save(&saved)?;
        Ok(true)
    }

    /// Remembers a newly held item. `false` means it was already shown.
    pub fn hold(&self, registration: &Registration, delivery: &Delivery) -> Result<bool, String> {
        let entry = held_entry(registration, delivery);
        let mut saved = self.saved.lock().unwrap_or_else(|p| p.into_inner());
        if saved.held.contains_key(&delivery.id) {
            return Ok(false);
        }
        let before = saved.clone();
        saved.held.insert(delivery.id.clone(), entry);
        trim_held(&mut saved.held);
        if let Err(error) = self.save(&saved) {
            *saved = before;
            return Err(error);
        }
        Ok(true)
    }

    pub fn approve(&self, id: &str) -> Result<Option<String>, String> {
        self.change(|saved| {
            let held = saved.held.remove(id)?;
            saved.dismissed.remove(id);
            saved.approved.insert(id.to_string());
            saved
                .decision_agents
                .insert(id.to_string(), held.agent.clone());
            trim(&mut saved.approved);
            trim_decision_agents(saved);
            Some(held.agent)
        })
    }

    pub fn dismiss(&self, id: &str) -> Result<Option<String>, String> {
        self.change(|saved| {
            let held = saved.held.remove(id)?;
            saved.approved.remove(id);
            saved.dismissed.insert(id.to_string());
            saved
                .decision_agents
                .insert(id.to_string(), held.agent.clone());
            trim(&mut saved.dismissed);
            trim_decision_agents(saved);
            Some(held.agent)
        })
    }

    /// Records the terminal outcome before the main delivery store is
    /// updated. If that independent write fails, reopening this policy still
    /// proves that the prompt must not be injected again.
    pub fn consume(&self, id: &str, agent: &str, outcome: PriorOutcome) -> Result<(), String> {
        self.change(|saved| {
            saved.consumed.insert(id.to_string(), outcome);
            saved
                .decision_agents
                .insert(id.to_string(), agent.to_string());
            while saved.consumed.len() > KEPT_DECISIONS {
                if let Some(first) = saved.consumed.keys().next().cloned() {
                    saved.consumed.remove(&first);
                    saved.decision_agents.remove(&first);
                }
            }
        })
    }

    pub fn finish(&self, id: &str) {
        let _ = self.change(|saved| remove_delivery_id(saved, id));
    }

    /// Removes approval state belonging to an agent that no longer exists.
    pub fn remove_agent(&self, agent: &str) -> Result<bool, String> {
        let mut saved = self.saved.lock().unwrap_or_else(|p| p.into_inner());
        let mut ids: BTreeSet<_> = saved
            .held
            .values()
            .filter(|held| held.agent == agent)
            .map(|held| held.id.clone())
            .collect();
        ids.extend(
            saved
                .decision_agents
                .iter()
                .filter(|(_, owner)| owner.as_str() == agent)
                .map(|(id, _)| id.clone()),
        );
        if ids.is_empty() {
            return Ok(false);
        }
        let before = saved.clone();
        for id in ids {
            remove_delivery_id(&mut saved, &id);
        }
        if let Err(error) = self.save(&saved) {
            *saved = before;
            return Err(error);
        }
        Ok(true)
    }

    /// The held IDs for one registration before its Relaycast queue is read.
    /// A pre-read snapshot keeps an older read from removing a message held by
    /// a push that arrived while the request was in flight.
    pub fn held_ids_for_agent(&self, agent: &str) -> BTreeSet<String> {
        self.saved
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .held
            .values()
            .filter(|held| held.agent == agent)
            .map(|held| held.id.clone())
            .collect()
    }

    /// Removes pre-existing approvals that disappeared from a successfully
    /// read Relaycast queue. The caller deliberately does not invoke this when
    /// the read fails, because absence is known only from a successful read.
    pub fn reconcile_queue(
        &self,
        held_before_read: &BTreeSet<String>,
        queued: &HashSet<&str>,
    ) -> Result<bool, String> {
        let missing: Vec<_> = held_before_read
            .iter()
            .filter(|id| !queued.contains(id.as_str()))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(false);
        }
        let mut saved = self.saved.lock().unwrap_or_else(|p| p.into_inner());
        let before = saved.clone();
        let mut changed = false;
        for id in missing {
            changed |= remove_delivery_id(&mut saved, &id);
        }
        if !changed {
            return Ok(false);
        }
        if let Err(error) = self.save(&saved) {
            *saved = before;
            return Err(error);
        }
        Ok(true)
    }

    pub fn set_restricted(&self, restricted: bool) -> Result<(), String> {
        self.change(|saved| saved.restricted = restricted)?;
        #[cfg(test)]
        self.note_state();
        Ok(())
    }

    pub fn set_session(&self, session_id: &str, direct: bool) -> Result<(), String> {
        self.change(|saved| {
            if direct {
                saved.ask_first_sessions.remove(session_id);
            } else {
                saved.ask_first_sessions.insert(session_id.to_string());
            }
        })
    }

    pub fn set_sender(&self, sender: &str, name: &str, allowed: bool) -> Result<(), String> {
        if allowed && self.organization_holds() {
            return Err(ORGANIZATION_HOLD_REFUSAL.to_string());
        }
        self.change(|saved| {
            if allowed {
                saved
                    .allowed_senders
                    .insert(sender.to_string(), name.to_string());
            } else {
                saved.allowed_senders.remove(sender);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::delivery::policy::Attachment;
    use crate::relay::store::Target;
    use std::collections::BTreeMap;
    use std::fs;

    fn registration(id: &str) -> Registration {
        Registration {
            owner_input_generation: None,
            name: "claude-review".into(),
            agent_id: "agent-1".into(),
            target: Target::new(SessionKind::ClaudeTerminal, id),
            title: "Review".into(),
            base_url: "https://cast.agentrelay.com".into(),
            registered_at: "2026-10-12T00:00:00Z".into(),
            workspace_key: None,
            machine_prefix: None,
            added_by_session: None,
            auto_activated: None,
            missing_since: None,
            archived_at: None,
            webhook: None,
            reply_with_final_answer: None,
            integration_channel_id: None,
            integration_channel_name: None,
            integrations: None,
            route_binding: None,
            spawn: None,
            mcp: None,
            alias: None,
            retired_aliases: None,
            cleared: None,
            registered_target: None,
            gate: None,
            control_url: None,
        }
    }

    fn delivery(id: &str, sender: &str) -> Delivery {
        Delivery {
            id: id.into(),
            sender: Some(sender.into()),
            sender_address: Some(format!("{sender}@desk")),
            text: Some("Please review this.".into()),
            ..Delivery::default()
        }
    }

    /// The organization's hold covers every harness: an admin delivers, by
    /// address or name; anyone else is held for a one-time approval, and no
    /// sender can be allowed for good until it is lifted.
    #[test]
    fn the_organization_holds_non_admins_in_every_harness() {
        let root = tempfile::tempdir().unwrap();
        let policy = ClaudeDeliveryPolicy::open(root.path());
        let mut codex = registration("thread-1");
        codex.target = Target::new(SessionKind::Codex, "thread-1");
        let from_sam = delivery("del-1", "sam");
        // An exception made before the rule stays saved.
        policy.set_sender("sam@desk", "Sam", true).unwrap();
        assert_eq!(policy.decide(&codex, &from_sam), Decision::Deliver);

        let admins = BTreeSet::from(["lead".to_string(), "ops@desk".to_string()]);
        assert!(policy.set_organization_hold(Some(admins.clone())));
        assert!(!policy.set_organization_hold(Some(admins)));
        assert_eq!(policy.decide(&codex, &from_sam), Decision::Hold);
        let claude = registration("11111111-1111-1111-1111-111111111111");
        assert_eq!(policy.decide(&claude, &from_sam), Decision::Hold);
        assert_eq!(
            policy.decide(&codex, &delivery("del-2", "lead")),
            Decision::Deliver
        );
        assert_eq!(
            policy.decide(&codex, &delivery("del-3", "ops")),
            Decision::Deliver
        );
        let unaddressed = Delivery {
            sender_address: None,
            ..delivery("del-4", "lead")
        };
        assert_eq!(policy.decide(&codex, &unaddressed), Decision::ReadQueue);
        // One message may be approved; a sender may not be allowed for good.
        assert!(policy.hold(&codex, &from_sam).unwrap());
        assert_eq!(
            policy.approve("del-1").unwrap().as_deref(),
            Some("claude-review")
        );
        assert_eq!(policy.decide(&codex, &from_sam), Decision::Deliver);
        assert_eq!(
            policy.set_sender("kim@desk", "Kim", true).unwrap_err(),
            ORGANIZATION_HOLD_REFUSAL
        );
        policy.set_sender("sam@desk", "Sam", false).unwrap();
        assert!(policy.status(&[]).organization_hold);
        // A message dismissed under the rule stays dismissed once it is lifted.
        let from_kim = delivery("del-6", "kim");
        assert!(policy.hold(&codex, &from_kim).unwrap());
        policy.dismiss("del-6").unwrap();
        // Lifted: every harness but Claude delivers as before.
        assert!(policy.set_organization_hold(None));
        assert_eq!(policy.decide(&codex, &from_kim), Decision::Dismiss);
        // An approved message whose injection is recorded is not injected
        // again once the rule is lifted, in any harness.
        let from_lee = delivery("del-7", "lee");
        assert!(policy.set_organization_hold(Some(BTreeSet::from(["lead".to_string()]))));
        assert!(policy.hold(&codex, &from_lee).unwrap());
        policy.approve("del-7").unwrap();
        assert!(policy.records_outcome(&codex, "del-7"));
        policy
            .consume("del-7", "claude-review", PriorOutcome::Delivered)
            .unwrap();
        assert!(policy.set_organization_hold(None));
        assert_eq!(
            policy.decide(&codex, &from_lee),
            Decision::Handled(PriorOutcome::Delivered)
        );
        assert!(!policy.records_outcome(&codex, "del-8"));
        assert_eq!(
            policy.decide(&codex, &delivery("del-5", "kim")),
            Decision::Deliver
        );
        assert!(!policy.status(&[]).organization_hold);
    }

    #[test]
    fn session_and_sender_controls_hold_then_approve() {
        let root = tempfile::tempdir().unwrap();
        let policy = ClaudeDeliveryPolicy::open(root.path());
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let message = delivery("del-1", "sam");
        assert_eq!(policy.decide(&registration, &message), Decision::Deliver);
        policy.set_restricted(true).unwrap();
        assert_eq!(policy.decide(&registration, &message), Decision::Hold);
        assert!(policy.hold(&registration, &message).unwrap());
        assert!(!policy.hold(&registration, &message).unwrap());
        assert_eq!(
            policy.approve("del-1").unwrap().as_deref(),
            Some("claude-review")
        );
        assert_eq!(policy.decide(&registration, &message), Decision::Deliver);
        policy.finish("del-1");
        policy.set_sender("sam@desk", "sam", true).unwrap();
        assert_eq!(policy.decide(&registration, &message), Decision::Deliver);
        policy.set_session(&registration.target.id, false).unwrap();
        assert_eq!(policy.decide(&registration, &message), Decision::Hold);
    }

    #[test]
    fn holding_the_same_delivery_again_does_not_touch_disk() {
        let root = tempfile::tempdir().unwrap();
        let policy = ClaudeDeliveryPolicy::open(root.path());
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let message = delivery("del-duplicate", "sam");
        assert!(policy.hold(&registration, &message).unwrap());

        let original = root.path().to_path_buf();
        let moved = original.with_extension("moved");
        fs::rename(&original, &moved).unwrap();
        fs::write(&original, b"not a directory").unwrap();
        assert!(!policy.hold(&registration, &message).unwrap());
        assert!(policy
            .hold(&registration, &delivery("del-new", "sam"))
            .is_err());
        fs::remove_file(&original).unwrap();
        fs::rename(&moved, &original).unwrap();
    }

    #[test]
    fn dismissal_survives_reopen_until_settled() {
        let root = tempfile::tempdir().unwrap();
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let message = delivery("del-2", "lee");
        let policy = ClaudeDeliveryPolicy::open(root.path());
        policy.set_session(&registration.target.id, false).unwrap();
        policy.hold(&registration, &message).unwrap();
        policy.dismiss("del-2").unwrap();
        let reopened = ClaudeDeliveryPolicy::open(root.path());
        assert_eq!(reopened.decide(&registration, &message), Decision::Dismiss);
    }

    #[test]
    fn an_unreadable_policy_holds_every_sender() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(FILE), b"not json").unwrap();
        let policy = ClaudeDeliveryPolicy::open(root.path());
        let registration = registration("11111111-1111-1111-1111-111111111111");
        assert_eq!(
            policy.decide(&registration, &delivery("del-3", "pat")),
            Decision::Hold
        );
    }

    #[test]
    fn addressless_pushes_are_read_from_the_queue_before_sender_policy() {
        let root = tempfile::tempdir().unwrap();
        let policy = ClaudeDeliveryPolicy::open(root.path());
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let mut message = delivery("del-addressless", "pat");
        message.sender_address = None;
        policy.set_restricted(true).unwrap();
        assert_eq!(policy.decide(&registration, &message), Decision::ReadQueue);
        assert!(policy.hold(&registration, &message).unwrap());
        let status = policy.status(std::slice::from_ref(&registration));
        assert_eq!(status.held[0].sender, "");
        assert_eq!(status.held[0].sender_name, "pat");

        message.sender_address = Some("pat@desk".into());
        assert_eq!(policy.decide(&registration, &message), Decision::Hold);
        policy.set_sender("pat@desk", "pat", true).unwrap();
        assert_eq!(policy.decide(&registration, &message), Decision::Deliver);
    }

    #[test]
    fn consumed_outcome_survives_reopen_until_main_store_recovers() {
        let root = tempfile::tempdir().unwrap();
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let message = delivery("del-consumed", "pat");
        let policy = ClaudeDeliveryPolicy::open(root.path());
        policy.set_session(&registration.target.id, false).unwrap();
        policy.hold(&registration, &message).unwrap();
        policy.approve(&message.id).unwrap();
        policy
            .consume(&message.id, &registration.name, PriorOutcome::Delivered)
            .unwrap();

        let reopened = ClaudeDeliveryPolicy::open(root.path());
        assert_eq!(
            reopened.decide(&registration, &message),
            Decision::Handled(PriorOutcome::Delivered)
        );
        reopened.finish(&message.id);
        assert_eq!(reopened.decide(&registration, &message), Decision::Hold);
    }

    #[test]
    fn changing_workspace_discards_workspace_bound_choices() {
        let root = tempfile::tempdir().unwrap();
        let policy = ClaudeDeliveryPolicy::open(root.path());
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let message = delivery("del-workspace", "pat");
        policy.use_workspace("workspace-one").unwrap();
        policy.set_restricted(true).unwrap();
        policy.set_sender("pat@desk", "pat", true).unwrap();
        policy.set_session(&registration.target.id, false).unwrap();
        policy.hold(&registration, &message).unwrap();
        policy.approve(&message.id).unwrap();
        policy
            .consume(&message.id, &registration.name, PriorOutcome::Delivered)
            .unwrap();

        policy.use_workspace("workspace-two").unwrap();
        let status = policy.status(std::slice::from_ref(&registration));
        assert!(status.restricted);
        assert!(status.allowed_senders.is_empty());
        assert!(status.held.is_empty());
        assert!(status.sessions[0].direct);
        assert_eq!(
            policy.decide(&registration, &message),
            Decision::Handled(PriorOutcome::Delivered)
        );
        let reopened = ClaudeDeliveryPolicy::open(root.path());
        assert_eq!(
            reopened.decide(&registration, &message),
            Decision::Handled(PriorOutcome::Delivered)
        );
    }

    #[test]
    fn held_approval_describes_attachments_and_is_removed_with_its_agent() {
        let root = tempfile::tempdir().unwrap();
        let policy = ClaudeDeliveryPolicy::open(root.path());
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let mut message = delivery("del-file", "pat");
        message.attachments.push(Attachment {
            file_id: "file-1".into(),
            filename: Some("review.png".into()),
            content_type: Some("image/png".into()),
            size_bytes: Some(512),
            ..Attachment::default()
        });
        policy.set_session(&registration.target.id, false).unwrap();
        policy.hold(&registration, &message).unwrap();
        let status = policy.status(std::slice::from_ref(&registration));
        assert!(status.held[0].text.contains("review.png"));
        assert!(status.held[0].text.contains("image/png"));
        assert!(policy.remove_agent(&registration.name).unwrap());
        assert!(policy.status(&[registration]).held.is_empty());
    }

    #[test]
    fn removing_an_agent_also_removes_its_pending_decision() {
        let root = tempfile::tempdir().unwrap();
        let policy = ClaudeDeliveryPolicy::open(root.path());
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let message = delivery("del-approved", "pat");
        policy.set_session(&registration.target.id, false).unwrap();
        policy.hold(&registration, &message).unwrap();
        policy.approve(&message.id).unwrap();
        assert_eq!(policy.decide(&registration, &message), Decision::Deliver);
        assert!(policy.remove_agent(&registration.name).unwrap());
        assert_eq!(policy.decide(&registration, &message), Decision::Hold);
    }

    #[test]
    fn held_collection_is_bounded_by_oldest_timestamp() {
        let mut held = BTreeMap::new();
        for index in 0..=KEPT_HELD {
            let id = format!("delivery-{index}");
            held.insert(
                id.clone(),
                Held {
                    id,
                    agent: "agent".into(),
                    session_id: "session".into(),
                    sender: "sender@desk".into(),
                    sender_name: "sender".into(),
                    text: String::new(),
                    held_at_ms: index as i64,
                },
            );
        }
        trim_held(&mut held);
        assert_eq!(held.len(), KEPT_HELD);
        assert!(!held.contains_key("delivery-0"));
    }

    #[test]
    fn a_successful_queue_read_durably_removes_only_expired_prior_holds() {
        let root = tempfile::tempdir().unwrap();
        let registration = registration("11111111-1111-1111-1111-111111111111");
        let active = delivery("active", "lee");
        let expired = delivery("expired", "pat");
        let later = delivery("later", "sam");
        let policy = ClaudeDeliveryPolicy::open(root.path());
        policy.set_session(&registration.target.id, false).unwrap();
        policy.hold(&registration, &active).unwrap();
        policy.hold(&registration, &expired).unwrap();

        let held_before_read = policy.held_ids_for_agent(&registration.name);
        // Approval may race the queue read. Reconciliation must clear its
        // decision too when Relaycast no longer has the delivery.
        assert!(policy.approve("expired").unwrap().is_some());
        // A push held after the read began was not in its response and must
        // not be removed by that older response.
        policy.hold(&registration, &later).unwrap();
        let queued = HashSet::from(["active"]);
        assert!(policy.reconcile_queue(&held_before_read, &queued).unwrap());

        let status = policy.status(std::slice::from_ref(&registration));
        let held: BTreeSet<_> = status.held.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(held, BTreeSet::from(["active", "later"]));
        assert_eq!(policy.decide(&registration, &expired), Decision::Hold);

        let reopened = ClaudeDeliveryPolicy::open(root.path());
        assert_eq!(reopened.decide(&registration, &expired), Decision::Hold);
        assert_eq!(reopened.status(&[registration]).held.len(), 2);
    }
}
