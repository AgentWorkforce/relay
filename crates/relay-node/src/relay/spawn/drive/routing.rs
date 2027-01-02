//! Watching spawned sessions, planning and routing approval DMs, and leader copies.
use super::{
    approval_text_with, driven_codex, permission_requester, send_approval_dm, watching, Leaders,
    PairConversation, LEADER_RESEND_AFTER, LEADER_SENDS, PLAN_KEPT,
};
use crate::relay::codex::app_server::drive::{self, Notice};
use crate::relay::contract::agents::WorkspaceLeader;
use crate::relay::daemon::Core;
use crate::relay::harness::runtime::ApprovalChannel;
use crate::relay::spawn::settings;
use crate::relay::store::{Registration, SpawnRequester};
use crate::relay::workspace::Secret;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// What one try at a leader's copy of an approval DM may do.
enum LeaderTry {
    /// Send it, to this name, which Relaycast gave the leader's id just now.
    Send(String),
    /// Not this try: something could not be asked. It counts as a try.
    Skip,
    /// Never again for this leader and request.
    Stop,
}

/// The approval DM of each request forwarded, by reference, as its first
/// try fixed it: every later try sends the same text under the same keys.
fn plans() -> MutexGuard<'static, HashMap<String, (Instant, String)>> {
    static PLANS: OnceLock<Mutex<HashMap<String, (Instant, String)>>> = OnceLock::new();
    PLANS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl Core {
    pub(crate) fn watch_spawned(&self, registration: &Registration) {
        if let Some(channel) = ApprovalChannel::for_spawn(registration) {
            (channel.watch)(self, registration);
        }
    }

    /// Idempotent across a spawn and later deliveries. A restarted core
    /// starts the watcher on its first subsequent delivery.
    pub(crate) fn watch_spawned_codex(&self, registration: &Registration) {
        let Some(core) = self.arc().filter(|_| driven_codex(registration)) else {
            return;
        };
        let thread = registration.target.id.clone();
        let watched = registration.target.clone();
        if !watching().insert(watched.clone()) {
            return;
        }
        let (agent_id, agent_name) = (registration.agent_id.clone(), registration.name.clone());
        tokio::spawn(async move {
            while !core.stopping() {
                let Some((registration, token)) = core
                    .agent_credential(&agent_name)
                    .filter(|(current, _)| current.agent_id == agent_id && driven_codex(current))
                else {
                    break;
                };
                for notice in drive::unforwarded(&thread) {
                    core.forward_to_owner(&registration, &token, &notice).await;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            watching().remove(&watched);
        });
    }

    /// Routes `notice` using `send_approval` and schedules any eligible
    /// leader or delegate copies. Until the main copy is delivered, the
    /// watcher retries it on each tick until the request expires.
    pub(crate) async fn forward_to_owner(
        &self,
        registration: &Registration,
        token: &Secret,
        notice: &Notice,
    ) {
        // A question goes to the question inbox instead, when escalation is
        // on; one it cannot send is forwarded as any other request.
        if self.escalate_codex_question(registration, notice).await {
            return;
        }
        // Its spawning agent, if the launch's lookup missed it; a lookup in
        // flight or failing leaves the notice pending for the next tick.
        let registration = &if notice.approvable {
            match self
                .with_recovered_requester(registration, &notice.reference)
                .await
            {
                Some(registration) => registration,
                None => return,
            }
        } else {
            registration.clone()
        };
        let requester = notice
            .approvable
            .then(|| self.requester_to_notify(registration))
            .flatten();
        let text = self.approval_plan(
            registration,
            token,
            &notice.reference,
            notice.approvable,
            |leaders| {
                approval_text_with(
                    &registration.name,
                    notice,
                    requester.as_ref().map(|r| r.name.as_str()),
                    leaders,
                )
            },
        );
        if self
            .send_approval(
                registration,
                token,
                &notice.reference,
                &text,
                requester,
                notice.approvable,
            )
            .await
        {
            drive::mark_forwarded(&notice.reference);
        }
    }

    /// The approval DM about `reference`, fixed by the first try to send
    /// it (`text`, told which workspace leaders may answer), so every
    /// later try sends the same text under the same keys. That first try
    /// also starts the leaders' copies (`notify_leaders`) when the request
    /// is `approvable` and leaders may answer: never again for the request,
    /// and never waited for. While the organization holds messages from
    /// senders who are not its admins, the text says only a leader that is
    /// one of its admins may answer: no other leader's answer is taken then
    /// (`approving_leader`). The text is fixed by that first try; a hold
    /// that begins or ends later changes who is sent copies and whose
    /// answer is taken, not the text.
    pub(crate) fn approval_plan(
        &self,
        registration: &Registration,
        token: &Secret,
        reference: &str,
        approvable: bool,
        text: impl Fn(Leaders) -> String,
    ) -> String {
        let leaders;
        let planned = {
            let mut plans = plans();
            plans.retain(|_, (at, _)| at.elapsed() < PLAN_KEPT);
            if let Some((_, text)) = plans.get(reference) {
                return text.clone();
            }
            leaders = if !approvable || !self.leaders_may_answer(registration) {
                Leaders::Not
            } else if self.claude_delivery.organization_holds() {
                Leaders::Admins
            } else {
                Leaders::Listed
            };
            let text = text(leaders);
            plans.insert(reference.into(), (Instant::now(), text.clone()));
            text
        };
        if leaders != Leaders::Not {
            self.notify_leaders(registration, token, reference, &planned);
        }
        // The machine owner's delegates Cloud names get a copy too, once,
        // in the background (`delegate::notify_delegates`).
        if approvable && self.delegates_may_answer(registration) {
            self.notify_delegates(registration, token, reference, &text(Leaders::Delegate));
        }
        planned
    }

    /// Routes a permission prompt for an agent-spawned session. An
    /// approvable prompt goes to the agent that spawned the session only,
    /// never also to the machine owner. The owner is sent it only when the
    /// owner asked for it, or when nobody else could answer and it would
    /// otherwise expire as a silent denial:
    ///
    /// - an `interactive` spawn, or a session the owner took over;
    /// - approvals from the spawning agent turned off by the owner
    ///   (`spawn_requester_approvals`, or native input from it), or a core
    ///   without an account, where the spawning agent may not answer;
    /// - no known spawning agent (`with_recovered_requester` looked again);
    /// - a spawning agent that is gone: Relaycast no longer gives its name
    ///   its immutable id;
    /// - a request that is not approvable (a choice, form, input or local
    ///   verification), which the spawning agent may never answer.
    ///
    /// While the organization holds messages from senders who are not its
    /// admins and does not count the spawning agent's name among them, the
    /// spawning agent may not answer either (`requester_to_notify`, read
    /// again here just before the send), so the owner is sent it.
    ///
    /// A failed lookup or send leaves it pending for a retry and eventual
    /// expiry.
    pub(crate) async fn send_approval(
        &self,
        registration: &Registration,
        token: &Secret,
        reference: &str,
        text: &str,
        requester: Option<SpawnRequester>,
        approvable: bool,
    ) -> bool {
        let spawner = approvable
            .then(|| permission_requester(registration))
            .flatten();
        let recipient = match (spawner, requester) {
            (Some(_), Some(requester)) => {
                // A name can be reused. Only send to it while Relaycast still
                // associates it with the requester's immutable id.
                match self
                    .holds_name(registration, &requester.name, &requester.agent_id)
                    .await
                {
                    Some(true) if self.organization_names_admin(&requester.name) => {
                        Some((requester.name, requester.agent_id))
                    }
                    // An organization hold begun since keeps the spawning
                    // agent from answering: no one else could.
                    Some(true) => self.verified_owner(registration).await,
                    // Not asked yet: send it again later.
                    None => return false,
                    // The spawning agent is gone: no one else could answer.
                    Some(false) => self.verified_owner(registration).await,
                }
            }
            // The machine owner turned off approvals from the spawning
            // agent (or this core has no account), so it may not answer.
            (Some(_), None) => self.verified_owner(registration).await,
            (None, _) => self.verified_owner(registration).await,
        };
        let Some((name, id)) = recipient else {
            return false;
        };
        send_approval_dm(&registration.base_url, token, reference, text, &name, &id)
            .await
            .is_ok()
    }

    /// Sends `text`, the approval DM about `reference`, to each workspace
    /// leader `leaders_to_notify` gives, in the background: each is sent
    /// one copy, sent again after a failure at most [`LEADER_SENDS`] times
    /// in all. Never the signed-in person, who has the owner's copy.
    ///
    /// Every try, the first included, checks again just before it sends
    /// (`leader_try`): the request is open, leaders may answer, the leader
    /// is still listed with its id and may answer this session, the
    /// organization's hold (if any) lets it answer, and Relaycast gives its
    /// name its id now. A copy goes only to a name Relaycast has just said
    /// is the leader's. Relaycast addresses a DM by name, not by id, so a
    /// name taken by another agent between that check and the send is
    /// not caught: the check narrows that window, it does not close it.
    fn notify_leaders(
        &self,
        registration: &Registration,
        token: &Secret,
        reference: &str,
        text: &str,
    ) {
        let Some(core) = self.arc() else {
            return;
        };
        let (registration, token) = (registration.clone(), token.clone());
        let (reference, text) = (reference.to_string(), text.to_string());
        tokio::spawn(async move {
            let person = core.current_identity().map(|person| person.agent_id);
            let leaders = core
                .leaders_to_notify(&registration)
                .await
                .into_iter()
                .filter(|leader| Some(&leader.agent_id) != person.as_ref());
            let (core, registration) = (&core, &registration);
            let (token, reference, text) = (&token, reference.as_str(), text.as_str());
            futures_util::future::join_all(leaders.map(|leader| {
                let copy = async move {
                    let id = &leader.agent_id;
                    for send in 0..LEADER_SENDS {
                        if send > 0 {
                            tokio::time::sleep(LEADER_RESEND_AFTER).await;
                        }
                        let name = match core.leader_try(registration, token, reference, id).await {
                            LeaderTry::Send(name) => name,
                            LeaderTry::Skip => continue,
                            LeaderTry::Stop => return,
                        };
                        let base_url = &registration.base_url;
                        if send_approval_dm(base_url, token, reference, text, &name, id)
                            .await
                            .is_ok()
                        {
                            return;
                        }
                    }
                };
                async move {
                    copy.await;
                    core.note_copy_settled();
                }
            }))
            .await;
        });
    }

    /// Counts a leader's or delegate's copy of an approval DM whose tries
    /// are over (sent, stopped or out of tries), for tests to wait on.
    pub(crate) fn note_copy_settled(&self) {
        #[cfg(test)]
        self.notice_copies_settled
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether one try at the leader `id`'s copy of the approval DM about
    /// `reference` may send it, and to which name. Each awaited check comes
    /// first and the request, the setting and the organization's hold are
    /// read again after them, so a change while Relaycast was asked wins.
    async fn leader_try(
        &self,
        registration: &Registration,
        token: &Secret,
        reference: &str,
        id: &str,
    ) -> LeaderTry {
        if self.open_request(registration, reference).await != Some(true)
            || !self.leaders_may_answer_now(registration)
            || !Self::leader_may_be(registration, id)
        {
            return LeaderTry::Stop;
        }
        let Some(listed) = self.verified_workspace_leaders_read(registration).await else {
            return LeaderTry::Skip;
        };
        let Some(leader) = listed.into_iter().find(|leader| leader.agent_id == id) else {
            return LeaderTry::Stop;
        };
        match self.holds_name(registration, &leader.name, id).await {
            Some(true) => {}
            Some(false) => return LeaderTry::Stop,
            None => return LeaderTry::Skip,
        }
        // Only into a conversation Relaycast lists with just the two of
        // them: never one someone else was added to, nor one the session
        // left (unlisted), whose other members a send cannot see.
        match self.pair_conversation(registration, token, id).await {
            PairConversation::Private => {}
            PairConversation::Absent | PairConversation::Shared => return LeaderTry::Stop,
            PairConversation::Unknown => return LeaderTry::Skip,
        }
        if self.open_request(registration, reference).await != Some(true)
            || !self.leaders_may_answer_now(registration)
        {
            return LeaderTry::Stop;
        }
        // While the organization holds, only an admin's answer is taken,
        // and its admins are named, not given by id: the verified name
        // must be one. Not this try otherwise: the hold may be lifted.
        if self.claude_delivery.organization_admin_name(&leader.name) == Some(false) {
            return LeaderTry::Skip;
        }
        LeaderTry::Send(leader.name)
    }

    /// Whether workspace leaders may answer `registration`'s approve/deny
    /// requests at all: a build with an account, a workspace that is not
    /// gate-only (`leader_approvals_unavailable`), approvals from workspace
    /// leaders and native input from spawning agents on
    /// (`settings::leader_approvals`), and a spawned session not taken
    /// over. Neither `spawn_requester_approvals` nor the approval profile
    /// (`interactive` included) counts: those limit the spawning agent, and
    /// a leader's approve or deny counts as the machine owner's would.
    pub(super) fn leaders_may_answer(&self, registration: &Registration) -> bool {
        self.plugins.account.is_some()
            && self.leader_approvals_unavailable().is_none()
            && self.store.read(settings::leader_approvals)
            && registration
                .spawn
                .as_ref()
                .is_some_and(|spawn| spawn.taken_over_at.is_none())
    }

    /// [`Self::leaders_may_answer`] for `registration` as the store saves it
    /// now: false once it is gone.
    pub(super) fn leaders_may_answer_now(&self, registration: &Registration) -> bool {
        self.store
            .read(|store| {
                store
                    .registrations
                    .iter()
                    .find(|saved| saved.agent_id == registration.agent_id)
                    .cloned()
            })
            .is_some_and(|saved| self.leaders_may_answer(&saved))
    }

    /// Whether `id` may answer as a leader of `registration`: not the
    /// session itself, nor the agent that spawned it (which keeps the
    /// spawning agent's rules). Only these two are refused: a session a
    /// leader asked another agent to spawn, or a leader that is itself a
    /// spawned session, is not.
    pub(super) fn leader_may_be(registration: &Registration, id: &str) -> bool {
        let requester = registration
            .spawn
            .as_ref()
            .and_then(|spawn| spawn.requester.as_ref())
            .map(|requester| requester.agent_id.as_str());
        !id.is_empty() && id != registration.agent_id && Some(id) != requester
    }

    /// The listed leaders to try to send an approval DM about a request of
    /// `registration` to, when leaders may answer it: from a list read
    /// successfully within `REFRESH_AFTER`, and neither the session nor its
    /// requester (which has its own copy). Each try checks the rest again
    /// (`leader_try`). Empty otherwise, and with the setting off.
    pub(crate) async fn leaders_to_notify(
        &self,
        registration: &Registration,
    ) -> Vec<WorkspaceLeader> {
        if !self.leaders_may_answer(registration) {
            return Vec::new();
        }
        self.verified_workspace_leaders(registration)
            .await
            .into_iter()
            .filter(|leader| Self::leader_may_be(registration, &leader.agent_id))
            .collect()
    }

    /// Whether `reference` is one of `registration`'s open requests, and
    /// then whether it may be approved (not a choice, form, input or local
    /// verification). An ended Claude's requests are not open: a message
    /// to it is settled as ended, never answered.
    pub(super) async fn open_request(
        &self,
        registration: &Registration,
        reference: &str,
    ) -> Option<bool> {
        ApprovalChannel::for_registration(self, registration)?
            .open_request(self, registration, reference)
            .await
    }
}
