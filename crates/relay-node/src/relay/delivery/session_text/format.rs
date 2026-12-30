//! Formatting relayed messages and framing sender authority lines.

use super::super::policy::{
    injected_text, with_attachments, with_leader_line, with_owner_authority_line,
    with_owner_delegate_line, with_owner_line, Delivery,
};
use super::InputSource;
use crate::relay::contract::agents::WorkspaceLeader;
use crate::relay::daemon::Core;
use crate::relay::store::{Registration, SessionKind};

pub(super) fn requester_native_input(
    enabled: bool,
    registration: &Registration,
    delivery: &Delivery,
) -> bool {
    enabled && crate::relay::spawn::from_requester(registration, delivery)
}

struct SenderClassification {
    owner: bool,
    native: bool,
    from_requester: bool,
    leader: Option<(WorkspaceLeader, InputSource)>,
    teammate: bool,
    owner_delegate: Option<i64>,
}

impl Core {
    /// Whether `delivery` is a teammate's direct message that the session's
    /// Claude plugin starts as a user turn: the setting is on unless turned
    /// off, the sender is identified, the session's plugin has polled
    /// recently (installed files alone prove nothing about a session opened
    /// before them, whose message would otherwise wait out a lease and be
    /// refused instead of reaching the peer inbox), and the session has a
    /// verified owner whose binding carries the turn. The owner's own
    /// messages are classified before this; a channel post or mention is
    /// never one. It never conveys the owner's permission authority.
    async fn teammate_native_turn(&self, registration: &Registration, delivery: &Delivery) -> bool {
        self.store.read(|store| store.teammate_native_input_on())
            && crate::relay::spawn::drive::direct_from(delivery, delivery.sender_id.as_deref())
            && self.claude_turn_route(registration).await
    }

    /// Whether the session's Claude plugin can start a relayed message as a
    /// user turn: it has polled recently and the session has a verified
    /// owner whose binding carries the turn (`teammate_native_turn`).
    async fn claude_turn_route(&self, registration: &Registration) -> bool {
        self.mobile_claude_plugins.plugin_seen(&registration.target)
            && self.mobile_handoff_binding(registration).await.is_some()
    }

    /// The workspace leader that sent `delivery`, when it is a direct
    /// message to the session from a leader's agent id (`relay::leaders`).
    /// A channel or group message is not one.
    async fn leader_sent(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<WorkspaceLeader> {
        let sender_id = delivery.sender_id.as_deref()?;
        if !crate::relay::spawn::drive::direct_from(delivery, Some(sender_id)) {
            return None;
        }
        self.workspace_leader(registration, sender_id).await
    }

    /// How a workspace leader's direct message reaches the session, when
    /// it does as a leader's: a spawned agent (not taken over) takes it as
    /// native input through its harness while `spawn_native_input` is on; a
    /// session the person started takes it as a Claude user turn while
    /// `teammate_native_input` is on and its plugin can start one. `None`
    /// otherwise: it is then a peer's message, like anyone else's.
    async fn leader_route(&self, registration: &Registration) -> Option<InputSource> {
        let spawned = registration
            .spawn
            .as_ref()
            .is_some_and(|spawn| spawn.taken_over_at.is_none());
        if spawned {
            let on = self
                .store
                .read(|store| store.extras.spawn_native_input != Some(false));
            return (on && self.plugins.spawner.native_input(&registration.target))
                .then_some(InputSource::Leader);
        }
        let on = self.store.read(|store| store.teammate_native_input_on());
        (on && self.claude_turn_route(registration).await).then_some(InputSource::Teammate)
    }

    /// Whether the agent that spawned `registration` directs it with the
    /// person's authority (`policy::OWNER_AUTHORITY_LINE`): native input
    /// from the spawning agent is on, as it is unless turned off, and this
    /// computer's ownership is verified (`owned_here`). Without both, the
    /// requester keeps the limited owner line. It changes what the session
    /// is told, never who may answer its permission requests
    /// (`spawn_requester_approvals`).
    pub(crate) fn requester_has_owner_authority(&self, registration: &Registration) -> bool {
        self.store
            .read(|store| store.extras.spawn_native_input != Some(false))
            && self.owned_here(registration)
    }

    /// Requester input is on unless turned off; whether it carries the
    /// person's authority is `requester_has_owner_authority`.
    fn spawner_native_turn(&self, registration: &Registration, delivery: &Delivery) -> bool {
        requester_native_input(
            self.store
                .read(|store| store.extras.spawn_native_input != Some(false)),
            registration,
            delivery,
        ) && self.plugins.spawner.native_input(&registration.target)
    }

    /// The text for `delivery` (as `saved`, with its attachments saved,
    /// when they were), the reply hint in it, and whether it is a native
    /// turn (`DeliveryRoute::native`). The verified owner's
    /// message (and platform-attested owner-bot input) is plain native user
    /// input as written. A missing native route never changes that selection
    /// to peer input. Everyone else's, the spawn's requester unless opted in,
    /// keeps the attribution, the reply hint and the host's note. Opted-in
    /// requester input retains reply context, as does a teammate's direct
    /// message that the session's
    /// Claude plugin starts as a user turn. Every direct message from the
    /// requester (`spawn::from_requester`), native input or not, carries
    /// `policy::OWNER_LINE` under its attribution, or
    /// `policy::OWNER_AUTHORITY_LINE` when the requester directs the session
    /// with the person's authority (`requester_has_owner_authority`). A
    /// workspace leader's
    /// direct message (`relay::leaders`, `leader_route`) to a spawned agent
    /// with `spawn_native_input` on, or to a person's Claude session with
    /// `teammate_native_input` on, is native input carrying
    /// `policy::leader_line` under its attribution; the spawn's own
    /// requester keeps its requester framing even when it is a leader.
    /// Everyone else's is a peer's.
    pub(crate) async fn session_text(
        &self,
        registration: &Registration,
        (delivery, saved): (&Delivery, Option<&Delivery>),
        via_webhook: bool,
        via_integration: bool,
    ) -> (String, Option<String>, InputSource) {
        // A spawned agent's requests are relayed from its first delivery on.
        self.watch_spawned(registration);
        let owner = match self.owner_native_selection(registration, delivery).await {
            Ok(owner) => owner,
            Err(crate::relay::owner_input::Failure::Refused(reason)) => {
                return (String::new(), None, InputSource::OwnerRefused(reason));
            }
            Err(_) => return (String::new(), None, InputSource::OwnerWaiting),
        };
        // Select durably before any further async lookup can fail.
        if owner == crate::relay::owner_input::NativeSelection::Verified {
            let _ = self.pin_native_input(registration, delivery);
        }
        self.format_session_text(
            registration,
            (delivery, saved),
            via_webhook,
            via_integration,
            owner != crate::relay::owner_input::NativeSelection::Peer,
        )
        .await
    }

    pub(in super::super) async fn format_session_text(
        &self,
        registration: &Registration,
        (delivery, saved): (&Delivery, Option<&Delivery>),
        via_webhook: bool,
        via_integration: bool,
        owner: bool,
    ) -> (String, Option<String>, InputSource) {
        let message = saved.unwrap_or(delivery);
        if owner {
            return self
                .format_owner_session_text(registration, delivery, message)
                .await;
        }
        let (hint, lines) = self
            .reply_and_host_lines(registration, delivery, via_webhook, via_integration)
            .await;
        let relayed = !via_webhook && !via_integration;
        let sender = self
            .classify_relayed_sender(registration, delivery, relayed)
            .await;
        let text = injected_text(message, &registration.name, via_webhook, lines.as_deref());
        let (text, source) = self.apply_sender_framing(registration, delivery, text, sender);
        (text, hint, source)
    }

    async fn format_owner_session_text(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        message: &Delivery,
    ) -> (String, Option<String>, InputSource) {
        let text = with_attachments(
            // Native messages have no attribution header. Keep a copied
            // approval line in their body from becoming a core frame.
            super::super::policy::frame::body(message.text.as_deref().unwrap_or_default()),
            &message.attachments,
        );
        // These harnesses answer through the session socket, without
        // an automatic transcript answer. Keep native reply commands,
        // never peer attribution or a peer authority disclaimer.
        let active_spawn = registration
            .spawn
            .as_ref()
            .is_some_and(|s| s.taken_over_at.is_none());
        let socket_reply_harness = !matches!(
            registration.target.kind,
            SessionKind::Codex | SessionKind::ClaudeTerminal | SessionKind::OpenCode
        );
        let hint = if active_spawn && socket_reply_harness {
            self.dm_reply_lines(registration, delivery).await
        } else {
            None
        };
        let text = match hint.as_deref() {
            Some(hint) => format!("{text}\n\n{hint}"),
            None => text,
        };
        (text, hint, InputSource::Owner)
    }

    async fn reply_and_host_lines(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        via_webhook: bool,
        via_integration: bool,
    ) -> (Option<String>, Option<String>) {
        let hint = if via_webhook || via_integration {
            None
        } else {
            self.dm_reply_lines(registration, delivery).await
        };
        // The app the session runs in may not show relayed messages to the
        // person; its note follows the reply hint, outside the sender's text.
        let (target, injector) = (registration.target.clone(), self.plugins.injector.clone());
        let note = tokio::task::spawn_blocking(move || injector.host_note(&target))
            .await
            .ok()
            .flatten();
        // Only the reply hint means the session answers by itself; the note
        // is not one, so it leaves the automatic answer on.
        let lines = match (hint.as_deref(), note) {
            (Some(hint), Some(note)) => Some(format!("{hint}\n{note}")),
            (hint, note) => hint.map(str::to_string).or(note),
        };
        (hint, lines)
    }

    async fn classify_relayed_sender(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        relayed: bool,
    ) -> SenderClassification {
        let owner = relayed && self.owner_to_spawned(registration, delivery).await;
        let native = owner || (relayed && self.spawner_native_turn(registration, delivery));
        // The spawn's own requester is never framed or routed as a leader,
        // whether or not the list names it.
        let from_requester = relayed && crate::relay::spawn::from_requester(registration, delivery);
        let leader = self
            .classify_leader_sender(
                registration,
                delivery,
                relayed && !native && !from_requester,
            )
            .await;
        let teammate = relayed
            && !native
            && leader.is_none()
            && self.teammate_native_turn(registration, delivery).await;
        // A bot the person operates hands over the person's routine work.
        // Only Agent Relay Cloud's verdict for this exact message says so
        // (`Core::owner_delegate_sent`), and only where nothing above
        // already framed the sender. A session whose host owns its input
        // takes such a bot's message on its inbox route as a peer's
        // (`owner_route_absent`); elsewhere the same verdict already made
        // it the owner's native input, or proved an ordinary peer.
        let check_delegate = relayed
            && !native
            && !teammate
            && !from_requester
            && leader.is_none()
            && delivery.sender.is_some();
        let owner_delegate = if check_delegate && self.owner_route_absent(registration).await {
            self.owner_delegate_sent(registration, delivery).await
        } else {
            None
        };
        SenderClassification {
            owner,
            native,
            from_requester,
            leader,
            teammate,
            owner_delegate,
        }
    }

    async fn classify_leader_sender(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        eligible: bool,
    ) -> Option<(WorkspaceLeader, InputSource)> {
        if !eligible {
            return None;
        }
        let leader = self.leader_sent(registration, delivery).await?;
        let source = self.leader_route(registration).await?;
        Some((leader, source))
    }

    fn apply_sender_framing(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
        sender: SenderClassification,
    ) -> (String, InputSource) {
        let text = if sender.native || sender.teammate {
            text.replacen(
                super::super::policy::PEER_HEADER,
                super::super::policy::NATIVE_HEADER,
                1,
            )
        } else if let Some((leader, _)) = &sender.leader {
            let text = text.replacen(
                super::super::policy::PEER_HEADER,
                super::super::policy::NATIVE_HEADER,
                1,
            );
            with_leader_line(&text, &leader.name)
        } else {
            text
        };
        // The spawning agent's message says so however it arrives: as a
        // native turn it would otherwise show only a sender's name, which
        // the session cannot tell from any other agent's. The verified
        // owner's own message is the person's, and never carries the line.
        let text = if sender.from_requester && !sender.owner {
            if self.requester_has_owner_authority(registration) {
                with_owner_authority_line(&text)
            } else {
                with_owner_line(&text)
            }
        } else {
            text
        };
        // Named as the attribution names the sender, which a kept copy
        // reads back (`policy::with_owner_delegate_line_again`).
        let text = match (sender.owner_delegate, delivery.sender.as_deref()) {
            (Some(expires_at_ms), Some(name)) => {
                self.remember_owner_delegate(delivery, expires_at_ms);
                with_owner_delegate_line(&text, name)
            }
            _ => text,
        };
        let source = if sender.native {
            InputSource::Requester
        } else if sender.teammate {
            InputSource::Teammate
        } else if let Some((_, source)) = sender.leader {
            source
        } else {
            InputSource::Peer
        };
        (text, source)
    }

    /// Remembers when the verdict behind `delivery`'s owner delegate line
    /// expires, forgetting every verdict that already has. Recorded under
    /// its delivery id, which delivery checks, and under its message id,
    /// which a kept copy's `read` checks (`Core::kept_owner_delegate_lapsed`);
    /// a re-check rebuilds a kept message with its message id as both.
    fn remember_owner_delegate(&self, delivery: &Delivery, expires_at_ms: i64) {
        let now = self.owner_input_now_ms();
        let mut state = self.receipt_state();
        state.owner_delegate_expiry.retain(|_, at| *at > now);
        for id in [&delivery.id, &delivery.message_id] {
            state
                .owner_delegate_expiry
                .insert(id.to_string(), expires_at_ms);
        }
    }

    /// Asks Cloud again for the verdict behind `text`'s owner delegate line
    /// when the one recorded here lapsed, or none is (after a restart), and
    /// records a positive one, as formatting `delivery` would
    /// (`Core::owner_delegate_sent`). For recovery of an offer handed over
    /// with that text, which advances it only on a current verdict. The line
    /// must name `delivery`'s own sender, and the session still have no
    /// owner route.
    pub(crate) async fn refresh_owner_delegate(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
    ) {
        if !self.owner_delegate_lapsed(&delivery.id, text)
            || super::super::policy::owner_delegate_name(text).as_deref()
                != delivery.sender.as_deref()
            || !self.owner_route_absent(registration).await
        {
            return;
        }
        if let Some(expires_at_ms) = self.owner_delegate_sent(registration, delivery).await {
            self.remember_owner_delegate(delivery, expires_at_ms);
        }
    }

    /// Whether a verdict recorded for `id` (a delivery or message id) is
    /// still current.
    fn owner_delegate_verdict_current(&self, id: &str) -> bool {
        let now = self.owner_input_now_ms();
        self.receipt_state()
            .owner_delegate_expiry
            .get(id)
            .is_some_and(|at| *at > now)
    }

    /// Whether `kept`'s proven owner delegate framing outlived its verdict.
    /// The seal proves only what this core wrote, not that the verdict
    /// behind it is still current, so a sealed read checks it as delivery
    /// does.
    pub(crate) fn kept_owner_delegate_lapsed(
        &self,
        kept: &crate::relay::message_pointer::Kept,
    ) -> bool {
        kept.verified_framing() == crate::relay::message_pointer::Framing::OwnerDelegate
            && !self.owner_delegate_verdict_current(&kept.message_id)
    }

    /// Whether `text` carries an owner delegate line whose verdict expired,
    /// or was never recorded here, so it may not reach the session as it is.
    /// Reads the recorded verdict without taking it, so concurrent reads of
    /// one message each see it; `remember_owner_delegate` drops it once it
    /// expires, and every new attempt records its own.
    pub(crate) fn owner_delegate_lapsed(&self, delivery_id: &str, text: &str) -> bool {
        super::super::policy::owner_delegate_framed(text)
            && !self.owner_delegate_verdict_current(delivery_id)
    }

    /// `text` as a read may show it now: without its owner delegate line
    /// once the verdict behind it lapsed (`owner_delegate_lapsed`).
    pub(crate) fn owner_delegate_current(&self, delivery_id: &str, text: String) -> String {
        match self.owner_delegate_lapsed(delivery_id, &text) {
            true => super::super::policy::without_owner_delegate_line(&text),
            false => text,
        }
    }
}
