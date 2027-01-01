//! Messaging anyone in the workspace, as you.
//!
//! You message as your one relay identity, which Agent Relay Cloud owns:
//! the same `human` agent the dashboard sends as, so the dashboard, macOS
//! and Linux share one conversation history.
//!
//! ```text
//! POST <site>/cloud/api/v1/workspaces/{id}/messaging/identity/credential ─▶ name, token
//! POST /v1/dm {to|address, text}          (as you) ─▶ conversation_id
//! GET  /v1/dm/conversations               (as you) ─▶ every 1:1 conversation
//! GET  /v1/dm/{id}/messages?limit=50      (as you) ─▶ history, newest first
//! GET  /v1/messages/{id}                  (as you) ─▶ thread_id, which history omits
//! GET  /v1/inbox                          (as you) ─▶ what is unread for you
//! POST /v1/messages/{id}/read             (as you) ─▶ read on every device
//! ```
//!
//! Cloud can recover the identity (a fresh token) at any time, which retires
//! the copy held here: a token Relaycast refuses is fetched again, once.
//!
//! On a gate-only install (the workspace names a relaygate, or the identity
//! route answers 403 `gate_only` with the gate's address, which is then
//! kept like the one a gate-only resolve names) there is no Cloud identity:
//! you enrol at the gate as one more agent, under a name derived from your
//! user id ([`gate_person_name`]), with the device token. Everything you
//! send and read then goes through the gate with the `rg_` token it issued,
//! which is renewed like an agent's (same name and recovery proof, so the
//! same agent id): at 80% of its lifetime, and once when the gate refuses it.
//!
//! ```text
//! POST <gate>/v1/register {name, recovery}  (device token) ─▶ agent_id, rg_ token
//! ```
//! Relaycast queues every reply to you as a delivery. On Relaycast an ack is
//! also a read (it moves your read position), so reading a conversation
//! acknowledges that conversation's deliveries only, after its page is
//! returned ([`acks`]); the others stay queued, and unread, until their
//! conversation is read or they expire. The identity's push socket wakes an
//! open conversation the moment one arrives.
//!
//! An exact `agent@machine` history is shown only with proof from server
//! history: the conversation must list exactly two participants with
//! immutable agent ids, and a message must attribute the exact address to
//! the peer's id. A cached conversation id or a matching name is never
//! enough, so a reused name or machine cannot inherit another identity's
//! history. A conversation without proof is looked for again at most once a
//! minute, sooner when a reply arrives, and then only in the conversations
//! that changed since they were read.
//!
//! The conversation listing is kept for [`LISTING_TTL`] for the account,
//! identity and token that read it, without its last messages, so following
//! an open conversation reads only its newest page. It is read again sooner
//! when a history read sees a new delivery, a push wake arrives, you send,
//! the token is refused, or you sign out or change account. A conversation
//! removed, re-bound or given other participants meanwhile (by another of
//! your machines, say, whose deliveries are not seen here) is noticed
//! within [`LISTING_TTL`]. A listing read while one of those drops it is
//! not kept. A history read whose delivery poll fails reads the listing,
//! so a pause or a refused token reaches the caller as before. A lookup
//! over the kept listing that finds no conversation runs again on a
//! listing read now: an empty answer, and an exact-address miss, rest only
//! on a listing read by that call.
//!
//! Every read as you is paced by the workspace's Relaycast pause
//! ([`crate::relay::backoff`]): while it lasts, a read is refused with the
//! time left instead of reaching Relaycast.

use crate::relay::backoff::WorkspaceScope;
use crate::relay::client;
#[cfg(test)]
use crate::relay::cloud_session::{CloudAccount, CloudError};
use crate::relay::contract::directory::MessagingOwner;
use crate::relay::daemon::Core;
#[cfg(test)]
use crate::relay::links::Endpoint;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::sdk_gaps;
use crate::relay::state::Listing;
#[cfg(test)]
use crate::relay::workspace::{Secret, Workspace};
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
#[cfg(test)]
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

/// Messages per history page.
pub const HISTORY_LIMIT: u32 = 50;
/// How long an exact-address lookup without proof is not repeated.
pub const EXACT_MISS_TTL: Duration = Duration::from_secs(60);
/// How long a conversation that proved an exact address is trusted for it
/// without its proof being read again. An address re-registered by another
/// agent is seen at most this late, and at once when the conversation's
/// peer is no longer the agent proved.
pub const PROOF_TTL: Duration = Duration::from_secs(600);

mod acks;
mod binding;
mod conversations;
mod history;
#[cfg(test)]
mod history_tests;
mod identity;
mod inbox;
#[cfg(test)]
mod inbox_tests;
mod lookup;
mod owner;
mod send;
mod state;

use binding::may_prove;
pub use binding::{endpoint_binding, threaded};
pub use conversations::{direct_conversations, find_conversation};
#[cfg(test)]
use state::LISTING_KEPT;
use state::{
    account_key, gate_identity_error, is_identity_workspace, paused, person_channel,
    person_gate_waiting, person_workspace_scope, sign_in_required, stored_workspace_of, text,
    workspace_changed, Checked, Listed, ListingKey, Proven, DETAILS_KEPT, PAUSED,
};
pub use state::{gate_person_name, DirectMessage, MessagingState, PersonIdentity, LISTING_TTL};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::backoff::RelaycastBackoff;

    const ME: &str = "ada-lovelace";

    fn conversation(id: &str, peer_id: &str) -> Value {
        json!({"id": id, "type": "1:1", "participants": [
            {"agent_id": "agent_person", "agent_name": ME},
            {"agent_id": peer_id, "agent_name": "reviewer"},
        ]})
    }

    #[test]
    fn team_plan_pause_also_gates_person_background_calls() {
        let team = Workspace {
            key: Secret::new("rk_team_workspace"),
            base_url: "https://relay.example".into(),
            workspace_id: Some("rw_team".into()),
            source: Default::default(),
            control_url: None,
            gate_url: None,
        };
        let person = PersonIdentity {
            name: "person".into(),
            agent_id: "agent_person".into(),
            token: Secret::new("at_person"),
            base_url: team.base_url.clone(),
        };
        let team_scope = WorkspaceScope::credential(&team.base_url, &team.key, "team");
        let person_scope = person_workspace_scope(&person, Some(&team), Some(&team.key));
        let gate = RelaycastBackoff::default();
        gate.record_error(
            &team_scope,
            &relaycast::RelayError::Api {
                code: "plan_limit_exceeded".into(),
                message: "limited".into(),
                status: 429,
                request_id: None,
                attempts: 1,
                retry_after_ms: Some(3_600_000),
                details: None,
            },
        );

        assert!(!gate.allowed(&person_scope));
    }

    #[test]
    fn only_the_account_workspace_proves_anything_about_person_sends() {
        let account = Workspace {
            key: Secret::new("rk_live_account00"),
            base_url: "https://cast.agentrelay.com".into(),
            workspace_id: Some("rw_account".into()),
            source: Default::default(),
            control_url: None,
            gate_url: None,
        };
        let person = PersonIdentity {
            name: "person".into(),
            agent_id: "agent_person".into(),
            token: Secret::new("at_person"),
            base_url: account.base_url.clone(),
        };
        let account_key = Some(&account.key);
        assert!(is_identity_workspace(&person, &account, account_key));
        // The CLI's workspace B on the same origin as account A is another
        // workspace: its roster says nothing about sends in A.
        let cli = Workspace {
            key: Secret::new("rk_live_cli_other"),
            workspace_id: None,
            source: crate::relay::workspace::WorkspaceSource::CliEnv("RELAY_WORKSPACE_KEY".into()),
            ..account.clone()
        };
        assert!(!is_identity_workspace(&person, &cli, account_key));
        // The CLI naming the account's own key is the account's workspace.
        let same = Workspace {
            key: account.key.clone(),
            ..cli.clone()
        };
        assert!(is_identity_workspace(&person, &same, account_key));
        // No account key, or another origin, proves nothing.
        assert!(!is_identity_workspace(&person, &account, None));
        let elsewhere = Workspace {
            base_url: "http://127.0.0.1:8787".into(),
            ..account.clone()
        };
        assert!(!is_identity_workspace(&person, &elsewhere, account_key));
        // Background calls as you are gated by your own token, not B's.
        assert_eq!(
            person_workspace_scope(&person, Some(&cli), account_key),
            WorkspaceScope::credential(&person.base_url, &person.token, "your messaging workspace"),
        );
    }

    #[test]
    fn a_gate_only_workspace_is_yours_when_you_enrolled_at_its_gate() {
        let gate = Workspace {
            key: Secret::default(),
            base_url: "https://gate.example".into(),
            workspace_id: Some("rw_account".into()),
            source: Default::default(),
            control_url: None,
            gate_url: Some("https://gate.example".into()),
        };
        let person = PersonIdentity {
            name: gate_person_name("user-1"),
            agent_id: "agent_person".into(),
            token: Secret::new("rg_person"),
            base_url: gate.base_url.clone(),
        };
        // The store's key is empty beside a gate, and never what decides.
        for account_key in [
            None,
            Some(&Secret::default()),
            Some(&Secret::new("rk_live_x")),
        ] {
            assert!(is_identity_workspace(&person, &gate, account_key));
        }
        let elsewhere = Workspace {
            base_url: "https://other-gate.example".into(),
            gate_url: Some("https://other-gate.example".into()),
            ..gate.clone()
        };
        assert!(!is_identity_workspace(&person, &elsewhere, None));
    }

    #[test]
    fn the_gate_name_of_a_person_is_stable_and_derived_from_the_user_id() {
        assert_eq!(gate_person_name("user-1"), "person-c6c289e49e9c05b2");
        assert_eq!(gate_person_name("user-1"), gate_person_name("user-1"));
        assert_ne!(gate_person_name("user-1"), gate_person_name("user-2"));
        assert!(!gate_person_name("ctl:x").starts_with("ctl:"));
    }

    #[test]
    fn a_desktop_address_proves_its_conversation_by_the_agent_id_it_embeds() {
        let address = "grok-relay-1d77b6@linux-host-233378063229464576";
        let mut conversation = conversation("dm_grok", "233378063229464576");
        conversation["participants"][1]["agent_name"] = json!("grok-relay-1d77b6");
        // No message carries the address: a socket reply never does.
        let reply = json!({"agent_id": "233378063229464576", "agent_name": "grok-relay-1d77b6", "text": "PONG"});
        assert_eq!(
            endpoint_binding(&conversation, std::slice::from_ref(&reply), address, ME),
            Some(("233378063229464576".into(), address.into()))
        );
        // Another agent's id, another name, or your own name proves nothing.
        assert_eq!(
            endpoint_binding(&conversation, &[], "grok-relay-1d77b6@linux-host-1", ME),
            None
        );
        assert_eq!(
            endpoint_binding(
                &conversation,
                &[],
                "other@linux-host-233378063229464576",
                ME
            ),
            None
        );
        let own = format!("{ME}@linux-host-agent_person");
        assert_eq!(endpoint_binding(&conversation, &[], &own, ME), None);
        // A machine label without a numeric id is no proof either.
        assert_eq!(
            endpoint_binding(&conversation, &[], "grok-relay-1d77b6@direct", ME),
            None
        );
    }

    // test_exact_history_fails_closed_without_matching_immutable_evidence.
    #[test]
    fn exact_history_fails_closed_without_matching_immutable_evidence() {
        let address = "reviewer@sf-frame-generation-2";
        let conversation = conversation("dm_old", "agent_reviewer_generation_2");
        for item in [
            json!({"agent_id": "agent_reviewer_generation_2", "agent_name": "reviewer", "agent_address": "reviewer@wrong-machine"}),
            json!({"agent_id": "agent_reviewer_generation_1", "agent_name": "reviewer", "agent_address": address}),
            json!({"agent_name": "reviewer", "agent_address": address}),
        ] {
            assert_eq!(
                endpoint_binding(&conversation, std::slice::from_ref(&item), address, ME),
                None,
                "{item}"
            );
        }
        let mut group = conversation.clone();
        group["participants"]
            .as_array_mut()
            .unwrap()
            .push(json!({"agent_id": "agent_other", "agent_name": "other"}));
        let proof = json!({"agent_id": "agent_reviewer_generation_2", "agent_name": "reviewer", "agent_address": address});
        assert_eq!(
            endpoint_binding(&group, std::slice::from_ref(&proof), address, ME),
            None
        );
        assert_eq!(
            endpoint_binding(&conversation, &[proof], address, ME),
            Some(("agent_reviewer_generation_2".into(), address.into()))
        );
        // Your own address never proves a peer conversation.
        let own = format!("{ME}@direct-person");
        assert_eq!(
            endpoint_binding(
                &conversation,
                &[json!({"agent_id": "agent_person", "agent_name": ME, "agent_address": own})],
                &own,
                ME
            ),
            None
        );
    }

    // test_finds_only_the_one_to_one_conversation.
    fn key(token: &str) -> ListingKey {
        (
            "account".into(),
            ME.into(),
            "https://cast.example".into(),
            Secret::new(token),
        )
    }

    #[test]
    fn a_kept_listing_holds_no_message_and_serves_only_its_own_key() {
        let mut listed = conversation("conv_1", "agent_peer");
        listed["last_message"] = json!({"id": "m1", "text": "a private body"});
        listed["participants"][0]["agent_bio"] = json!("a private bio");
        let kept = Listed::of(&listed);
        let held = kept.conversation.to_string();
        assert!(!held.contains("private"), "{held}");
        assert_eq!(kept.conversation["id"], "conv_1");
        assert!(kept.marked);

        let mut state = MessagingState::default();
        state.keep_listing(
            key("at_one"),
            std::slice::from_ref(&kept),
            state.listing_drops,
        );
        assert!(state.kept_listing(&key("at_one")).is_some());
        // Another token (a refused one replaced) or identity reads its own,
        // and the kept one is dropped.
        assert!(state.kept_listing(&key("at_two")).is_none());
        assert!(state.kept_listing(&key("at_one")).is_none());

        state.keep_listing(
            key("at_one"),
            std::slice::from_ref(&kept),
            state.listing_drops,
        );
        state.listing.as_mut().unwrap().at = Instant::now() - LISTING_TTL;
        assert!(state.kept_listing(&key("at_one")).is_none());

        state.keep_listing(
            key("at_one"),
            std::slice::from_ref(&kept),
            state.listing_drops,
        );
        state.forget_misses(None);
        assert!(state.listing.is_none());

        state.keep_listing(
            key("at_one"),
            &vec![kept.clone(); LISTING_KEPT + 1],
            state.listing_drops,
        );
        assert!(state.listing.is_none());
    }

    #[test]
    fn a_listing_read_before_a_drop_is_not_kept() {
        let kept = Listed::of(&conversation("conv_1", "agent_peer"));
        let mut state = MessagingState::default();
        // Expiry is not a drop: a read started before it is kept.
        let drops = state.listing_drops;
        state.keep_listing(key("at_one"), std::slice::from_ref(&kept), drops);
        state.listing.as_mut().unwrap().at = Instant::now() - LISTING_TTL;
        assert!(state.kept_listing(&key("at_one")).is_none());
        state.keep_listing(key("at_one"), std::slice::from_ref(&kept), drops);
        assert!(state.listing.is_some());

        for drop in [
            MessagingState::drop_listing as fn(&mut MessagingState),
            |state| state.forget_misses(None),
            |state| state.forget_misses(Some(&("w".into(), ME.into(), "peer".into()))),
            MessagingState::reset,
        ] {
            let drops = state.listing_drops;
            drop(&mut state);
            state.keep_listing(key("at_one"), std::slice::from_ref(&kept), drops);
            assert!(state.listing.is_none());
        }
    }

    #[test]
    fn finds_only_the_one_to_one_conversation() {
        let listing = vec![
            json!({"id": "g", "type": "group", "participants": [{"agent_name": "me"}, {"agent_name": "peer"}]}),
            json!({"id": "d", "type": "1:1", "participants": [{"agent_name": "me"}, {"agent_name": "peer"}]}),
        ];
        assert_eq!(
            find_conversation(&listing, "me", "peer").as_deref(),
            Some("d")
        );
        assert_eq!(find_conversation(&listing, "me", "other"), None);
        assert_eq!(direct_conversations(&listing, "me").len(), 1);
    }

    // RelaycastClient.threaded and test_real_dm_shape_recovers_thread….
    #[test]
    fn replies_read_beneath_their_parent() {
        let items = vec![
            json!({"id": "4", "agent_name": "reviewer", "text": "plain DM", "created_at": "2026-09-25T05:00:03Z"}),
            json!({"id": "3", "agent_name": "reviewer", "text": "answer to first", "created_at": "2026-09-25T05:00:02Z", "thread_id": "1"}),
            json!({"id": "2", "agent_name": ME, "text": "second question", "created_at": "2026-09-25T05:00:01Z"}),
            json!({"id": "1", "agent_name": ME, "text": "first question", "created_at": "2026-09-25T05:00:00Z"}),
            json!({"id": "1", "agent_name": ME, "text": "duplicate row", "created_at": "2026-09-25T05:00:00Z"}),
        ];
        let messages = threaded(&items, ME);
        let ids: Vec<&str> = messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["1", "3", "2", "4"]);
        assert!(messages[0].mine);
        assert!(!messages[1].mine);
        assert_eq!(messages[1].thread_id.as_deref(), Some("1"));
        // A cycle is harmless.
        let cycle = vec![
            json!({"id": "a", "agent_name": "x", "thread_id": "b"}),
            json!({"id": "b", "agent_name": "x", "thread_id": "a"}),
        ];
        assert_eq!(threaded(&cycle, ME).len(), 2);
    }

    #[test]
    fn attached_files_are_named_in_the_conversation() {
        let items = vec![
            json!({"id": "1", "agent_name": "peer", "text": "see", "created_at": "2026-09-25T05:00:00Z",
                "attachments": [{"file_id": "file_1", "filename": "shot.png", "content_type": "image/png", "size_bytes": 3}]}),
            json!({"id": "2", "agent_name": "peer", "text": "", "created_at": "2026-09-25T05:00:01Z",
                "attachments": [{"file_id": "file_2", "filename": "a\nb.pdf"}]}),
        ];
        let messages = threaded(&items, ME);
        assert_eq!(messages[0].text, "see\n📎 shot.png");
        assert_eq!(messages[1].text, "📎 a b.pdf");
    }
}
