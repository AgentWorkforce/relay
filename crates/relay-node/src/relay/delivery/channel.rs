//! Posts in channels an agent subscribed to, coalesced: the ordinary posts
//! of one channel read in the same pass of the agent's queue become one
//! injection, so a busy channel costs the session one turn per pass rather
//! than one per message. Direct messages, mentions and thread replies are
//! handled one by one as before ([`Core::handle`]).
//!
//! The at-most-once rules of [`super`] hold for each post in an injection:
//! each is recorded as injected (or in doubt, or refused) before it is
//! settled with Relaycast. Before a prompt is handed over it is written to
//! the [`ChannelPins`] journal; until it settles, every retry hands over
//! that exact prompt under the same ids, also after a restart, so a post is
//! never put into a second prompt ([`pins`]).

pub(super) mod pins;
mod prompt;
mod settle;

use super::channel_text::{batch_delivery_id, batch_key, fitting, thread_target};
use super::policy::{decide_for_agent, is_channel_post, Decision, Delivery};
use super::DeliveryState;
use crate::relay::claude_delivery_policy::Decision as ClaudeConsent;
use crate::relay::daemon::Core;
use crate::relay::inject::{DeliveryRoute, InjectOutcome};
use crate::relay::outbound::channels::thread_route;
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;
use pins::{ChannelPins, Pin, FILE_NAME};
use settle::Settle;
use std::collections::HashSet;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Instant;

/// The most posts put into one injection; the rest wait for the next pass.
pub const MAX_COALESCED: usize = 20;

/// The most bytes of post text and files one injection is composed to,
/// below the 65,536-byte prompt limit of the OpenCode and Grok routes, so
/// the attribution and reply lines still fit.
pub const PROMPT_BUDGET: usize = 48 * 1024;

/// One channel's posts from one queue read, in queue order.
type Group = (String, Vec<Delivery>);

fn group_post(groups: &mut Vec<Group>, channel: &str, post: Delivery) {
    match groups.iter_mut().find(|(id, _)| id == channel) {
        Some((_, posts)) => posts.push(post),
        None => groups.push((channel.to_string(), vec![post])),
    }
}

/// Whether a channel post is coalesced with its channel's others. One that
/// carries an owner approval (`has_owner_approval`) goes on its own, so its
/// approval is attested for it alone (`relay::delegation`) and never applies
/// to its neighbours.
fn batched(delivery: &Delivery, webhook: Option<&str>, integration: Option<&str>) -> bool {
    !delivery.has_owner_approval && is_channel_post(delivery, webhook, integration)
}

impl Core {
    pub(crate) fn delivery_state(&self) -> MutexGuard<'_, DeliveryState> {
        self.delivery.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `change` on the injection journal, loading it on first use.
    pub(super) fn with_pins<T>(&self, change: impl FnOnce(&mut ChannelPins) -> T) -> T {
        let mut state = self.delivery_state();
        let pins = state
            .channel_pins
            .get_or_insert_with(|| ChannelPins::load(self.config.app_data_dir.join(FILE_NAME)));
        change(pins)
    }

    /// Handles one queue read: each subscribed channel's posts together,
    /// after every other delivery.
    pub(super) async fn handle_pending(
        self: &Arc<Core>,
        deliveries: &[Delivery],
        registration: &Registration,
        whole: bool,
    ) {
        let webhook = registration.webhook.as_ref().map(|w| w.channel_id.as_str());
        let integration = registration.integration_channel_id.as_deref();
        let queued: HashSet<&str> = deliveries.iter().map(|d| d.id.as_str()).collect();
        if whole {
            let _ = self.with_pins(|pins| pins.retain_queued(&registration.agent_id, &queued));
        }
        // What is still queued, by message id (a recorded batch by the id it
        // was handed over with), unless the read stopped at a full page.
        let mut pending: Vec<String> = deliveries
            .iter()
            .filter(|d| d.is_pending())
            .map(|d| d.message_id.clone())
            .collect();
        pending.extend(self.with_pins(|pins| pins.keys_for(&registration.agent_id)));
        // Every queue feeding the session: its own and its aliases'.
        let queues = self
            .store
            .read(|store| {
                store
                    .registration_for(&registration.target)
                    .map(|r| r.agent_ids())
            })
            .unwrap_or_else(|| vec![registration.agent_id.clone()]);
        self.plugins.injector.note_pending(
            &registration.target,
            &registration.agent_id,
            &queues,
            whole.then_some(pending.as_slice()),
        );
        let mut groups = Vec::new();
        for delivery in deliveries.iter().filter(|d| d.is_pending()) {
            // Sent under either of the session's names: acknowledged, not injected.
            let own = self.sent_by_itself(delivery, registration);
            // T3 checks each sender and final admission independently. Keep its
            // channel posts on that same checked path, without batch pins.
            let post = registration.target.kind != crate::relay::store::SessionKind::T3
                && !own
                && batched(delivery, webhook, integration)
                && !self.native_input_selected(registration, delivery);
            match delivery.channel_id.as_deref().filter(|_| post) {
                Some(channel) => group_post(&mut groups, channel, delivery.clone()),
                None => self.handle(delivery, registration, false).await,
            }
        }
        for (_, posts) in groups {
            for post in self.handle_channel_posts(posts, registration).await {
                self.handle(&post, registration, false).await;
            }
        }
    }

    /// Injects the posts that are ready, under the agent's lock; returns
    /// the others (already handled, held for approval, skipped) for
    /// [`Core::handle`] to settle one by one.
    async fn handle_channel_posts(
        self: &Arc<Core>,
        posts: Vec<Delivery>,
        read: &Registration,
    ) -> Vec<Delivery> {
        let lock = self.agent_locks.get(&read.name);
        let _delivering = lock.lock().await;
        let current = self
            .agent_credential(&read.name)
            .filter(|(active, _)| active.agent_id == read.agent_id);
        let Some((registration, token)) = current else {
            return Vec::new();
        };
        if self.stopping() || registration.missing_since.is_some() {
            return Vec::new();
        }
        let _ = self.scope_claude_delivery();
        // A post waiting for its retry stays in the queue for the drain
        // that retry scheduled; handing it on could inject it alone once due.
        let now = Instant::now();
        let posts: Vec<Delivery> = posts
            .into_iter()
            .filter(|post| !self.waiting(post, now))
            .collect();
        let (native, posts): (Vec<_>, Vec<_>) = posts
            .into_iter()
            .partition(|post| self.native_input_selected(&registration, post));
        let pinned = self.with_pins(|pins| {
            pins.find(&registration.agent_id, posts.iter().map(|p| p.id.as_str()))
        });
        if let Some(pin) = pinned {
            let (members, rest): (Vec<_>, Vec<_>) =
                posts.into_iter().partition(|p| pin.members.contains(&p.id));
            if !rest.is_empty() {
                self.request_drain(&registration.name);
            }
            self.inject_pinned(&registration, &token, pin, members)
                .await;
            return native;
        }
        let (ready, mut others): (Vec<_>, Vec<_>) = posts
            .into_iter()
            .partition(|post| self.post_ready(post, &registration));
        others.extend(native);
        let take = fitting(&ready, MAX_COALESCED, PROMPT_BUDGET);
        if take < ready.len() {
            self.request_drain(&registration.name);
        }
        if take > 0 {
            let batch = ready.into_iter().take(take).collect();
            // A batch the organization's hold now covers is not pinned: its
            // posts go one by one, held or delivered on their own.
            others.extend(self.inject_posts(&registration, &token, batch).await);
        }
        others
    }

    /// Whether `post` waits for a retry that is not yet due.
    fn waiting(&self, post: &Delivery, now: Instant) -> bool {
        let state = self.delivery_state();
        state
            .retries
            .get(&post.id)
            .is_some_and(|retry| retry.after > now)
    }

    /// Whether `post` can go into a new injection now: still a post in a
    /// subscribed channel for the registration as it is now (a webhook or
    /// integration channel added since the queue read routes as before),
    /// not handled before, injected by policy, and consented to.
    fn post_ready(&self, post: &Delivery, registration: &Registration) -> bool {
        let webhook = registration.webhook.as_ref().map(|w| w.channel_id.as_str());
        let integration = registration.integration_channel_id.as_deref();
        is_channel_post(post, webhook, integration)
            && !self.store.read(|s| s.was_handled(&post.id))
            && decide_for_agent(post, &registration.name, webhook, integration) == Decision::Inject
            && self.claude_delivery.decide(registration, post) == ClaudeConsent::Deliver
    }

    /// The reply routes `posts` open that the session does not hold yet:
    /// only those are taken back if the injection fails, so a thread an
    /// earlier prompt already showed stays answerable.
    fn new_routes(
        &self,
        registration: &Registration,
        channel: &str,
        posts: &[Delivery],
    ) -> Vec<String> {
        let held = self.reply_parents(&registration.name);
        let mut routes: Vec<String> = Vec::new();
        for post in posts {
            let route = thread_route(channel, thread_target(post));
            if !held.contains(&route) && !routes.contains(&route) {
                routes.push(route);
            }
        }
        routes
    }

    async fn inject_posts(
        self: &Arc<Core>,
        registration: &Registration,
        token: &Secret,
        batch: Vec<Delivery>,
    ) -> Vec<Delivery> {
        if self.batch_held(registration, &batch) {
            return batch;
        }
        let mut original = batch.clone();
        let channel_id = batch
            .first()
            .and_then(|p| p.channel_id.clone())
            .unwrap_or_default();
        let workspace = self.relaycast_registration_scope(registration, token);
        let Some(channel) = self.channel_name(registration, token, &channel_id).await else {
            // Replying needs the name; the posts wait rather than carry
            // commands for a channel that may not exist.
            let settle = Settle::new(registration, token, &workspace, &batch);
            self.posts_failed(&settle, "The channel's name could not be read.".into());
            return Vec::new();
        };
        let posts = self.with_files(batch, registration, token).await;
        let (posts, text) = self.fitted_prompt(registration, &channel, posts).await;
        if posts.len() < original.len() {
            // The others are still queued, for the next pass.
            original.truncate(posts.len());
            self.request_drain(&registration.name);
        }
        let routes = self.new_routes(registration, &channel, &posts);
        let pin = Pin {
            agent_id: registration.agent_id.clone(),
            delivery_id: batch_delivery_id(&posts),
            key: batch_key(&posts),
            members: posts.iter().map(|p| p.id.clone()).collect(),
            text,
            routes,
            reply_post: settle::automatic_answer_post(registration, &posts, true)
                .map(pins::ReplyPost::from),
        };
        #[cfg(test)]
        if let Some(hook) = self.delivery_state().before_pin.take() {
            hook();
        }
        // Queue-read credit acquires the store before delivery state. Keep
        // the native lookup outside the pin lock. Hand-over checks it again
        // after reloading the store, before submitting the saved prompt.
        if original
            .iter()
            .any(|post| self.native_input_selected(registration, post))
        {
            return original;
        }
        #[cfg(test)]
        let between = self.delivery_state().between_check_and_pin.take();
        // The pin is the hand-over: once saved, every retry hands this batch
        // over as it is. A hold that began while the batch was prepared is
        // checked here, in one step with the save, under the delivery lock
        // the hold setter also takes (`Core::set_organization_hold`): if it
        // now covers a post, nothing is pinned and the batch goes back to be
        // handled post by post.
        let saved = self.with_pins(|pins| {
            if self.batch_held(registration, &original) {
                return Ok(false);
            }
            #[cfg(test)]
            if let Some(hook) = between {
                hook();
            }
            pins.insert(pin.clone()).map(|()| true)
        });
        match saved {
            Ok(true) => {}
            Ok(false) => return original,
            Err(error) => {
                let settle = Settle::new(registration, token, &workspace, &posts);
                self.posts_failed(&settle, format!("Could not save the injection. {error}"));
                return Vec::new();
            }
        }
        // Every new thread may be answered once the prompt is visible.
        for route in &pin.routes {
            self.authorize_reply_parent(registration, route);
        }
        self.hand_over(registration, token, &pin, &posts).await;
        Vec::new()
    }

    /// Whether the organization's hold now covers a post of `batch`, which
    /// is then not pinned (`inject_posts`).
    fn batch_held(&self, registration: &Registration, batch: &[Delivery]) -> bool {
        self.claude_delivery.organization_holds()
            && batch.iter().any(|post| {
                matches!(
                    self.claude_delivery.decide(registration, post),
                    ClaudeConsent::Hold | ClaudeConsent::ReadQueue
                )
            })
    }

    /// Hands a recorded injection over again, exactly as it was, settling
    /// whichever of its posts are still queued.
    async fn inject_pinned(
        self: &Arc<Core>,
        registration: &Registration,
        token: &Secret,
        pin: Pin,
        members: Vec<Delivery>,
    ) {
        for route in &pin.routes {
            self.authorize_reply_parent(registration, route);
        }
        self.hand_over(registration, token, &pin, &members).await;
    }

    async fn hand_over(
        self: &Arc<Core>,
        registration: &Registration,
        token: &Secret,
        pin: &Pin,
        posts: &[Delivery],
    ) {
        let injector = self.plugins.injector.clone();
        let refreshed = self.store.reload().ok().and_then(|()| {
            self.store.read(|store| {
                let (current, credential) =
                    store.credential_for_agent_id(&registration.agent_id)?;
                if current.target != registration.target
                    || current.base_url != registration.base_url
                    || current.workspace_key != registration.workspace_key
                    || current.owner_input_generation != registration.owner_input_generation
                    || current.missing_since.is_some()
                    || &credential != token
                {
                    return None;
                }
                crate::relay::copilot::delivery_registration(store, &current)
                    .and_then(|r| crate::relay::antigravity::delivery_registration(store, &r))
            })
        });
        let Some(registered) = refreshed else {
            let workspace = self.relaycast_registration_scope(registration, token);
            let settle = Settle {
                routes: &pin.routes,
                pin_key: Some(&pin.key),
                members: &pin.members,
                ..Settle::new(registration, token, &workspace, posts)
            };
            self.settle_posts(
                &settle,
                InjectOutcome::Waiting(
                    "Waiting to verify the channel batch's current registration.".into(),
                ),
            )
            .await;
            return;
        };
        let (delivery_id, key, text) = (pin.delivery_id.clone(), pin.key.clone(), pin.text.clone());
        let native_member = || {
            pin.members.iter().any(|id| {
                self.native_input_selected(
                    registration,
                    &Delivery {
                        id: id.clone(),
                        ..Delivery::default()
                    },
                )
            })
        };
        let (reply_post, outcome) = if native_member() {
            // A previously frozen batch may already have been accepted. Its
            // prompt cannot be changed or replayed with a native member.
            (
                None,
                InjectOutcome::InDoubt(
                    "A channel batch member now requires native delivery.".into(),
                ),
            )
        } else {
            match pin.reply_delivery(registration.target.kind, posts) {
                Ok(reply_post) => {
                    let channel = reply_post
                        .as_ref()
                        .and_then(|p| p.channel_id.clone())
                        .or_else(|| posts.iter().find_map(|p| p.channel_id.clone()));
                    let answer_ref = reply_post
                        .as_ref()
                        .map(|post| post.message_id.clone())
                        .unwrap_or(key);
                    let spawner = self.plugins.spawner.clone();
                    let outcome = tokio::task::spawn_blocking(move || {
                        let route = DeliveryRoute {
                            delivery_id: &delivery_id,
                            message_id: &answer_ref,
                            reason: Some("message"),
                            channel_id: channel.as_deref(),
                            ..DeliveryRoute::default()
                        };
                        spawner.deliver_registered(&*injector, &registered, &route, &text)
                    })
                    .await
                    .unwrap_or_else(|_| {
                        InjectOutcome::InDoubt("the injection stopped unexpectedly".into())
                    });
                    (reply_post, outcome)
                }
                Err(reason) => (None, InjectOutcome::InDoubt(reason)),
            }
        };
        if matches!(outcome, InjectOutcome::Delivered) {
            // Delivered stays delivered; this only watches whether a
            // terminal Claude Code session reads it.
            self.watch_inbox(registration, &pin.key);
        }
        let workspace = self.relaycast_registration_scope(registration, token);
        let settle = Settle {
            answer_post: reply_post.as_ref(),
            routes: &pin.routes,
            pin_key: Some(&pin.key),
            members: &pin.members,
            ..Settle::new(registration, token, &workspace, posts)
        };
        self.settle_posts(&settle, outcome).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posts_group_by_channel_in_first_seen_order() {
        let post = |id: &str| Delivery {
            id: id.into(),
            ..Delivery::default()
        };
        let mut groups = Vec::new();
        group_post(&mut groups, "ch_b", post("1"));
        group_post(&mut groups, "ch_a", post("2"));
        group_post(&mut groups, "ch_b", post("3"));
        let shape: Vec<(String, Vec<String>)> = groups
            .into_iter()
            .map(|(channel, posts)| (channel, posts.into_iter().map(|p| p.id).collect()))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("ch_b".to_string(), vec!["1".to_string(), "3".to_string()]),
                ("ch_a".to_string(), vec!["2".to_string()]),
            ]
        );
    }

    /// A core and a registration whose channel's name is already known, so
    /// preparing a batch of plain posts touches no network.
    fn channel_core() -> (tempfile::TempDir, Arc<Core>, Registration) {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(home.path().join("core.sock"))
                .unwrap(),
            home: home.path().into(),
            app_data_dir: home.path().join("app-data"),
            env: Default::default(),
            version: "test".into(),
            host_name: "channel-test".into(),
            rediscover_every: std::time::Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        };
        let (core, _) = Core::with_plugins(config, crate::relay::daemon::Plugins::default());
        core.delivery_state()
            .channel_names
            .insert("ch_swarm".into(), "swarm".into());
        let registration: Registration = serde_json::from_value(serde_json::json!({
            "name": "codex-api", "agentID": "agent-1",
            "target": {"kind": "codex", "id": "thread-1"},
            "title": "API", "baseURL": "http://127.0.0.1:1",
            "registeredAt": "2026-11-17T00:00:00Z"
        }))
        .unwrap();
        assert!(core
            .store
            .update(|store| store.add(registration.clone(), Secret::new("token")))
            .unwrap());
        (home, core, registration)
    }

    /// The reply lines a packaged profile build gives its Codex chats name
    /// that profile's own MCP entry, in channel posts and DMs alike; other
    /// sessions keep the stock entry.
    #[tokio::test]
    async fn a_profile_builds_codex_replies_name_its_own_mcp_entry() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(
                home.path().join("core.com.agentrelay.desktop.alpha.sock"),
            )
            .unwrap(),
            home: home.path().into(),
            app_data_dir: home.path().join("com.agentrelay.desktop.alpha"),
            env: Default::default(),
            version: "test".into(),
            host_name: "channel-test".into(),
            rediscover_every: std::time::Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        };
        let (core, _) = Core::with_plugins(config, crate::relay::daemon::Plugins::default());
        let registration = |name: &str, kind: &str, id: &str| -> Registration {
            serde_json::from_value(serde_json::json!({
                "name": name, "agentID": format!("agent-{name}"),
                "target": {"kind": kind, "id": id}, "title": "API",
                "baseURL": "http://127.0.0.1:1", "registeredAt": "2026-11-17T00:00:00Z",
                "mcp": crate::relay::hosted_mcp::SERVER_NAME,
            }))
            .unwrap()
        };
        let codex = registration("codex-api", "codex", "thread-1");
        let claude = registration("claude-api", "claude-terminal", "claude-1");
        for row in [&codex, &claude] {
            assert!(core
                .store
                .update(|store| store.add(row.clone(), Secret::new("token")))
                .unwrap());
        }
        let dm = Delivery {
            id: "d-1".into(),
            message_id: "m-1".into(),
            sender: Some("alice".into()),
            ..Delivery::default()
        };
        for (row, server) in [(&codex, "agent-relay-alpha"), (&claude, "agent-relay")] {
            let channel = core
                .channel_prompt_lines(row, "swarm", &[post("1", "alice")])
                .await;
            let dm = core.dm_reply_lines(row, &dm).await.unwrap();
            for lines in [channel, dm] {
                assert!(lines.contains(&format!("({server} MCP")), "{lines}");
                if server != "agent-relay" {
                    assert!(!lines.contains("agent-relay MCP"), "{lines}");
                }
            }
        }
    }

    fn post(id: &str, sender: &str) -> Delivery {
        Delivery {
            id: id.into(),
            message_id: format!("m-{id}"),
            channel_id: Some("ch_swarm".into()),
            sender: Some(sender.into()),
            sender_address: Some(format!("{sender}@desk")),
            text: Some("hello".into()),
            ..Delivery::default()
        }
    }

    /// The gate at the start of `inject_posts`: a hold already on when the
    /// batch arrives returns it unpinned.
    #[tokio::test]
    async fn a_hold_already_on_returns_the_batch() {
        let (_home, core, registration) = channel_core();
        let batch = vec![post("1", "lead"), post("2", "stranger")];
        core.claude_delivery
            .set_organization_hold(Some(["lead".to_string()].into()));
        let back = core
            .inject_posts(&registration, &Secret::new("token"), batch.clone())
            .await;
        assert_eq!(back, batch);
        assert!(core
            .with_pins(|pins| pins.keys_for(&registration.agent_id))
            .is_empty());
    }

    /// The gate at the pin: with the hold off when the batch arrives and
    /// turned on while it is prepared, nothing is pinned or handed over, and
    /// the batch goes back to be handled post by post, where the admin's
    /// post delivers and the other is held.
    #[tokio::test]
    async fn a_hold_that_starts_while_the_batch_is_prepared_is_caught_at_the_pin() {
        let (_home, core, registration) = channel_core();
        let batch = vec![post("1", "lead"), post("2", "stranger")];
        let holder = core.clone();
        core.delivery_state().before_pin = Some(Box::new(move || {
            holder
                .claude_delivery
                .set_organization_hold(Some(["lead".to_string()].into()));
        }));
        assert!(!core.claude_delivery.organization_holds());
        let back = core
            .inject_posts(&registration, &Secret::new("token"), batch.clone())
            .await;
        assert!(core.claude_delivery.organization_holds(), "the hook ran");
        assert_eq!(back, batch);
        assert!(core
            .with_pins(|pins| pins.keys_for(&registration.agent_id))
            .is_empty());
        assert!(core.delivery_state().before_pin.is_none());
        let decided: Vec<_> = back
            .iter()
            .map(|post| core.claude_delivery.decide(&registration, post))
            .collect();
        assert_eq!(decided, vec![ClaudeConsent::Deliver, ClaudeConsent::Hold]);
    }

    /// A hold set through the core while a batch is between its final check
    /// and its pin save waits for the save: the check and the save are one
    /// step, so the batch is either caught or already handed over.
    #[tokio::test]
    async fn a_hold_cannot_slip_between_the_check_and_the_pin() {
        let (_home, core, registration) = channel_core();
        let batch = vec![post("1", "lead"), post("2", "stranger")];
        let setter = core.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = done.clone();
        let thread = std::sync::Arc::new(std::sync::Mutex::new(None));
        let handle = thread.clone();
        core.delivery_state().between_check_and_pin = Some(Box::new(move || {
            *handle.lock().unwrap() = Some(std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                setter.set_organization_hold(Some(["lead".to_string()].into()));
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
            started_rx.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            // The setter is blocked on the lock this step holds.
            assert!(!done.load(std::sync::atomic::Ordering::SeqCst));
        }));
        let back = core
            .inject_posts(&registration, &Secret::new("token"), batch)
            .await;
        thread.lock().unwrap().take().unwrap().join().unwrap();
        // The hold arrived after the pin: the batch was handed over whole,
        // as the documented rule says, and the hold is now on.
        assert!(back.is_empty());
        assert_eq!(
            core.with_pins(|pins| pins.keys_for(&registration.agent_id))
                .len(),
            1
        );
        assert!(core.claude_delivery.organization_holds());
    }

    #[test]
    fn the_budget_leaves_room_below_the_prompt_limit() {
        const { assert!(PROMPT_BUDGET + 8 * 1024 < 65_536) };
    }

    #[tokio::test]
    async fn repeated_channel_batch_failures_increment_retry_backoff() {
        let (_home, core, registration) = channel_core();
        let token = Secret::new("token");
        let workspace =
            crate::relay::backoff::WorkspaceScope::id("http://127.0.0.1:1", "rw_test", "test");
        let posts = [post("d-1", "alice")];
        let settle = Settle::new(&registration, &token, &workspace, &posts);

        core.posts_failed(&settle, "busy".into());
        let first = core.delivery_state().retries.get("d-1").unwrap().failures;
        assert_eq!(first, 1);

        core.posts_failed(&settle, "still busy".into());
        let second = core.delivery_state().retries.get("d-1").unwrap().failures;
        assert_eq!(second, 2);
    }

    #[tokio::test]
    async fn a_mixed_batch_wakes_each_retry_delay_once() {
        let (_home, core, registration) = channel_core();
        let token = Secret::new("token");
        let workspace =
            crate::relay::backoff::WorkspaceScope::id("http://127.0.0.1:1", "rw_test", "test");
        let posts = [post("d-1", "alice")];
        let settle = Settle::new(&registration, &token, &workspace, &posts);

        core.posts_failed(&settle, "busy".into());
        let first = core.delivery_state().retries.get("d-1").unwrap().failures;
        assert_eq!(first, 1);

        let mixed = [post("d-1", "alice"), post("d-2", "bob"), post("d-3", "bob")];
        let settle = Settle::new(&registration, &token, &workspace, &mixed);
        let mut delays = core.channel_retry_delays(&settle);
        delays.sort_by(f64::total_cmp);
        assert_eq!(delays, [3.0, 6.0]);
    }
}

#[cfg(test)]
mod approval_batch_tests {
    use super::*;

    #[test]
    fn a_channel_post_with_an_owner_approval_is_never_coalesced() {
        let post = Delivery {
            id: "d1".into(),
            message_id: "m1".into(),
            reason: Some("message".into()),
            channel_id: Some("ch_ops".into()),
            text: Some("merge it".into()),
            ..Delivery::default()
        };
        assert!(batched(&post, None, None));
        let approval = Delivery {
            has_owner_approval: true,
            ..post.clone()
        };
        assert!(!batched(&approval, None, None));
        assert!(
            is_channel_post(&approval, None, None),
            "still a channel post"
        );
    }
}
