//! How a message gets into a local session.
//!
//! The delivery runtime decides what to inject and settles it with
//! Relaycast; an `Injector` owns the session-specific route (Codex queue,
//! IPC or app-server; Claude Code inbox or CLI) and the session's own
//! transcript. The daemon is built with one; until the session bridges are
//! in, `NoInjector` leaves every delivery waiting in Relaycast's queue.

use crate::relay::outbound;
use crate::relay::store::{Registration, SessionKind, Target};
use std::path::PathBuf;

/// Original provider stores captured from the route that took the input.
/// Read-only observation must never resolve a replacement worker's home.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum InputStore {
    Codex { home: PathBuf, sqlite_home: PathBuf },
    Unavailable,
}

impl InputStore {
    pub(crate) fn checked(self) -> Self {
        match &self {
            Self::Codex { home, sqlite_home }
                if home.is_absolute()
                    && sqlite_home.is_absolute()
                    && home.to_str().is_some()
                    && sqlite_home.to_str().is_some() =>
            {
                self
            }
            _ => Self::Unavailable,
        }
    }
}

/// `WaitingForTurn` reasons from a spawned session's own harness when it did
/// not take the message: the Codex thread or Claude session was busy, so the
/// harness wrote nothing and the message is still only in Relaycast's queue.
/// Nothing on the provider side orders it yet, so a later direct message
/// must wait behind it (`delivery::turn_wait_taken`) instead of taking the
/// next turn first.
pub(crate) const SPAWNED_CODEX_BUSY: &str = "Codex is finishing its current turn";
pub(crate) const SPAWNED_CLAUDE_BUSY: &str = "Claude is finishing its current turn";
pub(crate) const SPAWNED_CLAUDE_REQUEST_OPEN: &str =
    "Claude is waiting for an answer to its request";

/// What happened to one injection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InjectOutcome {
    /// The session's own route confirmed it has the message: acknowledge.
    Delivered,
    /// It certainly did not arrive; safe to try again after a backoff.
    Retry(String),
    /// Nothing can take it now (the session is not running, or a host has
    /// not consumed it yet): leave it queued, look again shortly.
    Waiting(String),
    /// The provider durably accepted the exact message into its own queue,
    /// but has not recorded it in the session yet. Keep observing that queue
    /// and transcript; an age limit must not cancel a message that will run
    /// when the current turn ends.
    Accepted(String),
    /// As `Accepted`, while the session runs a turn: the provider takes the
    /// message only once that turn ends, so it is not yet visible there.
    WaitingForTurn(String),
    /// It may have arrived: never send it again, and report it failed.
    InDoubt(String),
    /// It certainly did not arrive, and the session's route refused it in a
    /// way no retry can change (an archived Claude app session, an id that
    /// names no session): fail it permanently, never acknowledge it.
    Refused(String),
}

/// Who a delivery is from and where it was posted, for routes that keep a
/// session per conversation (OpenClaw) rather than one per agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeliveryRoute<'a> {
    pub delivery_id: &'a str,
    pub message_id: &'a str,
    /// `dm`, `mention`, `thread-reply` or `message`.
    pub reason: Option<&'a str>,
    pub channel_id: Option<&'a str>,
    pub sender: Option<&'a str>,
    /// The sender's Relaycast agent id, as Relaycast stamped it.
    pub sender_id: Option<&'a str>,
    pub sender_address: Option<&'a str>,
    /// Native provider input (`spawn::launch::Message::native`). Transport
    /// alone grants no authority; Core classifies the authenticated sender.
    pub native: bool,
    /// Native owner input must not use the ordinary injection fallback if
    /// the selected spawned harness disappears before hand-over.
    pub require_native: bool,
    /// Monotonic deadline until which Cloud permits the Fast tier for this
    /// exact post-send voice message and native session. `None` means ordinary
    /// service. Core sets this only after its authenticated Cloud lookup, never
    /// from sender metadata alone.
    pub voice_fast_until: Option<std::time::Instant>,
}

impl<'a> DeliveryRoute<'a> {
    pub fn of(delivery: &'a crate::relay::delivery::policy::Delivery) -> DeliveryRoute<'a> {
        DeliveryRoute {
            delivery_id: &delivery.id,
            message_id: &delivery.message_id,
            reason: delivery.reason.as_deref(),
            channel_id: delivery.channel_id.as_deref(),
            sender: delivery.sender.as_deref(),
            sender_id: delivery.sender_id.as_deref(),
            sender_address: delivery.sender_address.as_deref(),
            native: false,
            require_native: false,
            voice_fast_until: None,
        }
    }

    /// The same route, as a native turn or not.
    pub fn native(self, native: bool) -> DeliveryRoute<'a> {
        DeliveryRoute { native, ..self }
    }

    pub fn require_native(self) -> DeliveryRoute<'a> {
        DeliveryRoute {
            native: true,
            require_native: true,
            ..self
        }
    }

    pub fn voice_fast_until(
        self,
        voice_fast_until: Option<std::time::Instant>,
    ) -> DeliveryRoute<'a> {
        DeliveryRoute {
            voice_fast_until,
            ..self
        }
    }
}

/// The last pre-submission admission can wait without creating a terminal
/// refusal. Legacy Boolean guards retain their permanent-denial contract.
pub trait NativeAdmission {
    fn check(&self) -> Result<(), InjectOutcome>;
}
impl<F: Fn() -> bool + ?Sized> NativeAdmission for F {
    fn check(&self) -> Result<(), InjectOutcome> {
        if self() {
            Ok(())
        } else {
            Err(InjectOutcome::Refused(
                "Native input authorization changed.".into(),
            ))
        }
    }
}
pub struct CheckedAdmission<F>(pub F);
impl<F: Fn() -> Result<(), InjectOutcome>> NativeAdmission for CheckedAdmission<F> {
    fn check(&self) -> Result<(), InjectOutcome> {
        (self.0)()
    }
}

/// The session side of delivery, implemented per session kind.
///
/// Every method may block (process spawns, socket I/O, transcript reads);
/// the runtime calls them on a blocking thread, one delivery at a time per
/// agent.
pub trait Injector: Send + Sync + 'static {
    /// A passive approval observer for an already accepted native mobile turn.
    /// The implementation must prove its original window and client-message/turn.
    fn codex_mobile_control(
        &self,
        _registration: &Registration,
        _message: &str,
    ) -> Option<Box<dyn crate::relay::codex_mobile::provider::Control>> {
        None
    }
    /// The current registered runtime can accept native user input and
    /// correlate its answer without peer framing. This does not promise
    /// remote approval support. Never resume a session to establish it.
    fn native_continuation(&self, _registration: &Registration) -> bool {
        false
    }

    /// An earlier attempt selected native mode. This reads durable intent,
    /// independently of current provider availability; it never submits input.
    fn native_continuation_reserved(
        &self,
        _registration: &Registration,
        _route: &DeliveryRoute<'_>,
    ) -> bool {
        false
    }

    /// Explicit native route after the core verifies the signed-in owner.
    /// Unsupported or changed runtimes must refuse, never fall back to peers.
    /// Recheck `admit` immediately before a new provider submission, after
    /// blocking discovery/preflight; existing receipts remain observable.
    fn inject_native(
        &self,
        _registration: &Registration,
        _route: &DeliveryRoute<'_>,
        _text: &str,
        _admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        InjectOutcome::Refused("Native mobile continuation is unavailable for this session.".into())
    }

    /// This adapter can report an exact native turn for this route.
    fn native_turn_receipts(&self, _registration: &Registration) -> bool {
        false
    }

    fn inject_native_with_receipt(
        &self,
        registration: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        _accepted: &(dyn Fn(crate::relay::codex::TurnReceipt) + Send + Sync),
    ) -> InjectOutcome {
        self.inject_native(registration, route, text, admit)
    }

    /// Provider-confirmed full input item in this exact session and turn.
    /// Queue acceptance, hidden history and socket writes cannot implement this.
    fn consumed_input(&self, _target: &Target, _message_id: &str, _text: &str) -> Option<String> {
        None
    }

    fn input_store(&self, _target: &Target, _message_id: &str) -> Option<InputStore> {
        None
    }

    /// Resolve and freeze the actual input route before its first submission.
    fn prepare_input_store(&self, target: &Target, message_id: &str) -> Option<InputStore> {
        self.input_store(target, message_id)
    }

    /// Release a receipt-only route pin when admission falls back before dispatch.
    fn abandon_input_store_preparation(
        &self,
        _target: &Target,
        _message_id: &str,
        _not_submitted: bool,
    ) {
    }

    /// The original binding is durable; pending route tracking can be freed.
    fn input_store_persisted(&self, _target: &Target, _message_id: &str) {}

    /// Progress only the original handoff. New submissions require positive
    /// provider proof that its original offer was not taken; otherwise observe.
    fn progress_input_handoff(
        &self,
        _target: &Target,
        _message_id: &str,
        _text: &str,
        _store: Option<&InputStore>,
        _resume_untaken_offer: bool,
    ) -> Option<InjectOutcome> {
        None
    }

    fn consumed_input_in_store(
        &self,
        target: &Target,
        message_id: &str,
        text: &str,
        _store: Option<&InputStore>,
    ) -> Option<String> {
        self.consumed_input(target, message_id, text)
    }

    /// Puts `text` into the session through the session's own route.
    fn inject(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome;

    /// Relay Connect's route into a session. Other injectors inherit the
    /// ordinary route; the local injector queues Codex handoffs through the
    /// Codex router.
    fn inject_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.inject(target, message_id, text)
    }

    /// Observes a Connect handoff the provider already accepted. The
    /// default route is unchanged, while Codex overrides this to prohibit a
    /// second queue write. The default submits, so this is not a generic
    /// read-only observer: local notices use `observe_local_notice`.
    fn observe_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.inject_connect(target, message_id, text)
    }

    /// Reads what became of a local coordination notice this injector was
    /// handed under `message_id` (`Core::observe_local_notice`), without
    /// submitting anything. There is no text: an implementation must answer
    /// from the provider's own queue and transcript, and must never call a
    /// delivery method (`inject`, `inject_connect`, `observe_connect`,
    /// `inject_routed`, `inject_spawned`) or a spawner's route. A route with
    /// no provably read-only receipt keeps this default.
    fn observe_local_notice(
        &self,
        _registration: &Registration,
        _message_id: &str,
    ) -> crate::relay::local_notices::NoticeObservation {
        crate::relay::local_notices::NoticeObservation::Unsupported
    }

    /// Registration-aware delivery for routes whose immutable authority is
    /// captured at registration time. Existing routes retain the simpler
    /// target-only implementation.
    fn inject_registered(
        &self,
        registration: &Registration,
        _delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        self.inject(&registration.target, message_id, text)
    }

    /// As `inject_registered`, for routes that also need who sent the
    /// message and where (`DeliveryRoute`).
    fn inject_routed(
        &self,
        registration: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
    ) -> InjectOutcome {
        self.inject_registered(registration, route.delivery_id, route.message_id, text)
    }

    /// The messages (by id) the queue of agent `source`, one of the agent
    /// ids whose queues feed `target` (`queues`), still holds for it, as the
    /// delivery runtime just read them; `None` when the read did not return
    /// the whole queue. Routes that keep messages in order behind one the
    /// session may hold (Codex) let only pending ones taken up from a
    /// transcript hold later ones back; others need nothing.
    fn note_pending(
        &self,
        _target: &Target,
        _source: &str,
        _queues: &[String],
        _message_ids: Option<&[String]>,
    ) {
    }

    /// As `inject_routed`, trying a spawned agent's own harness route
    /// (`spawned`) first. A taken-over Codex spawn is no longer the
    /// spawner's to drive, and a spawned Codex turn that cannot take the
    /// message yet shares the router's stall/recovery accounting.
    fn inject_spawned(
        &self,
        registration: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
        spawned: &dyn Fn() -> Option<InjectOutcome>,
    ) -> InjectOutcome {
        self.inject_spawned_checked(registration, route, text, spawned, None)
    }

    fn inject_spawned_checked(
        &self,
        registration: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
        spawned: &dyn Fn() -> Option<InjectOutcome>,
        admit: Option<&(dyn NativeAdmission + Send + Sync)>,
    ) -> InjectOutcome {
        let outcome = registration
            .spawn
            .as_ref()
            .filter(|spawn| spawn.harness != "codex" || spawn.taken_over_at.is_none())
            .and_then(|_| spawned())
            .unwrap_or_else(|| {
                if route.require_native {
                    InjectOutcome::Waiting(
                        "Waiting for the original native owner input route.".into(),
                    )
                } else {
                    self.inject_routed(registration, route, text)
                }
            });
        if registration.target.kind != crate::relay::store::SessionKind::Codex {
            return outcome;
        }
        match outcome {
            // The message is already with the turn (its queue or hook): a
            // plain wait from the router would revoke its reply permission,
            // so only an outcome recovery settled replaces it.
            InjectOutcome::WaitingForTurn(_) => {
                let recovered = if route.require_native {
                    admit.and_then(|admit| {
                        self.waiting_codex_turn_checked(registration, route.message_id, text, admit)
                    })
                } else {
                    self.waiting_codex_turn(registration, route.message_id, text)
                };
                match recovered {
                    None | Some(InjectOutcome::Waiting(_)) => outcome,
                    Some(refused @ InjectOutcome::Refused(_)) => {
                        self.forget_codex_wait(&registration.target, route.message_id);
                        refused
                    }
                    Some(recovered) => recovered,
                }
            }
            InjectOutcome::Waiting(_) | InjectOutcome::Accepted(_) => outcome,
            _ => {
                self.forget_codex_wait(&registration.target, route.message_id);
                outcome
            }
        }
    }

    /// Cancels a session-side handoff that has not yet become a turn. Most
    /// routes deliver immediately and have nothing to cancel; Codex's
    /// terminal queue removes the relay-owned item with this message id.
    fn cancel(&self, _target: &Target, _message_id: &str) {}

    /// Cancels the Connect-specific handoff route when it differs from the
    /// normal registered-agent route.
    fn cancel_connect(&self, target: &Target, message_id: &str) {
        self.cancel(target, message_id)
    }

    /// The lines telling the session how to answer through the relay-send
    /// socket, when the socket is serving and this session's process could
    /// be identified on it; `None` otherwise, so a session is never handed a
    /// command that always fails. `to` (a name) or `address` names the
    /// recipient; `reply_to` is the message being answered.
    fn reply_hint(
        &self,
        target: &Target,
        to: Option<&str>,
        address: Option<&str>,
        reply_to: &str,
    ) -> Option<String> {
        self.reply_hint_with_token(target, to, address, reply_to, None)
    }

    /// [`Self::reply_hint`] whose send command carries `session_token`, the
    /// session's own send token (`relay::session_tokens`), when one is given.
    fn reply_hint_with_token(
        &self,
        target: &Target,
        to: Option<&str>,
        address: Option<&str>,
        reply_to: &str,
        session_token: Option<&str>,
    ) -> Option<String> {
        let (socket, needs_probe) = self.relay_socket(target)?;
        outbound::reply_hint_with_token(
            &socket,
            to,
            address,
            reply_to,
            target.kind,
            needs_probe,
            session_token,
        )
    }

    /// The command this session can run to fetch attachment `file_id`
    /// later through the session socket, under the same conditions as
    /// [`Injector::reply_hint`]; `None` by default.
    fn fetch_hint(&self, target: &Target, file_id: &str) -> Option<String> {
        let (socket, needs_probe) = self.relay_socket(target)?;
        outbound::fetch_hint(&socket, file_id, target.kind, needs_probe)
    }

    /// The session socket this session can use, and whether it must use the
    /// probe client rather than curl, when the socket is serving and this
    /// session's process can be identified on it; `None` otherwise, so a
    /// session is never handed a command that always fails.
    fn relay_socket(&self, _target: &Target) -> Option<(PathBuf, bool)> {
        None
    }

    /// A line asking the session to show the relayed message to the person,
    /// when the app it runs in does not display it (a Claude Code session in
    /// Conductor, which shows the reply but not the message); `None`
    /// otherwise.
    fn host_note(&self, _target: &Target) -> Option<String> {
        None
    }

    /// Whether `text` is short enough to hand to `target` as one prompt. A
    /// channel's posts are split into prompts that are.
    fn prompt_fits(&self, target: &Target, text: &str) -> bool {
        target.kind != SessionKind::Aside || crate::relay::aside::Platform::HERE.fits(text)
    }

    /// What a session's own input route (the Claude plugin's user turn)
    /// hands over in place of relayed `text` while relay messages are
    /// hidden: the pointer text `inject` gives a terminal session, with the
    /// text kept for `read`. Unlike a Claude `inject`, which is held
    /// until the session `delivers_directly()`, this route is not held: the
    /// session's own input takes it at once. `None` sends `text` whole.
    fn native_pointer(&self, _target: &Target, _message_id: &str, _text: &str) -> Option<String> {
        None
    }

    /// Why the session's own route holds a message it was just handed for
    /// the person's approval, as the activity log says it (Claude Code's
    /// `crossSessionInbound`); `None` when it shows the message.
    fn held_for_approval(&self, _target: &Target) -> Option<String> {
        None
    }

    /// Whether the Codex thread `target` has recorded the relayed message
    /// carrying `message_ref`, in a turn of its own or one it went on.
    fn codex_recorded(&self, _target: &Target, _message_ref: &str) -> bool {
        false
    }

    /// Queued app-server deliveries blocked by a silent active Codex turn.
    fn codex_inbox_stall(
        &self,
        _target: &Target,
    ) -> Option<crate::relay::claude::inbox::InboxStall> {
        None
    }

    /// A spawned harness retained its approval-driving connection but cannot
    /// take this message yet. Share the router's stall/recovery accounting.
    fn waiting_codex_turn(
        &self,
        _registration: &Registration,
        _message_id: &str,
        _text: &str,
    ) -> Option<InjectOutcome> {
        None
    }

    fn waiting_codex_turn_checked(
        &self,
        _registration: &Registration,
        _message_id: &str,
        _text: &str,
        _admit: &(dyn NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        None
    }

    fn forget_codex_wait(&self, _target: &Target, _message_id: &str) {}

    /// Whether a relayed message started `turn` of the Codex thread
    /// `target`, as a `codex queue` delivery does: a turn Conductor does not
    /// show, so Agent Relay's Stop hook hands nothing over at its end.
    fn relay_started_turn(&self, _target: &Target, _turn: &str) -> bool {
        false
    }

    /// The session's final answer to the turn whose prompt carried
    /// `message_ref`, once that turn is over; `None` while it runs or when
    /// the transcript cannot say (see `delivery::final_answer`).
    fn final_answer(&self, target: &Target, message_ref: &str) -> Option<String>;

    fn final_answer_registered(
        &self,
        registration: &Registration,
        message_ref: &str,
    ) -> Option<String> {
        self.final_answer(&registration.target, message_ref)
    }

    /// The questions OpenCode's question tool is waiting on in a managed
    /// OpenCode session's own server (`opencode_existing::pending_questions`);
    /// `None` for any other session, or when the server cannot be proven or
    /// read.
    fn opencode_questions(&self, _registration: &Registration) -> Option<Vec<serde_json::Value>> {
        None
    }

    /// Answers a managed OpenCode session's pending question once, through
    /// its own server (`opencode_existing::reply_question`), only while
    /// `proceed` still answers true right before the reply goes.
    fn opencode_reply(
        &self,
        _registration: &Registration,
        _request_id: &str,
        _answers: &serde_json::Value,
        _proceed: &(dyn Fn() -> bool + Send + Sync),
    ) -> crate::relay::opencode_existing::ReplyOutcome {
        crate::relay::opencode_existing::ReplyOutcome::Unavailable
    }

    /// The last `max` bytes of a terminal Claude Code session's transcript,
    /// for the inbox check (`claude::inbox`). `None` for any other session,
    /// or a transcript that is missing or unreadable.
    fn inbox_transcript_tail(
        &self,
        _target: &Target,
        _max: u64,
    ) -> Option<crate::relay::claude::inbox::Tail> {
        None
    }
}

/// No session bridges: deliveries wait in Relaycast's queue.
pub struct NoInjector;

impl Injector for NoInjector {
    fn inject(&self, _: &Target, _: &str, _: &str) -> InjectOutcome {
        InjectOutcome::Waiting("No route into this kind of session on this computer.".into())
    }

    fn reply_hint(&self, _: &Target, _: Option<&str>, _: Option<&str>, _: &str) -> Option<String> {
        None
    }

    fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod native_route_tests {
    use super::*;

    struct NoPeer;
    impl Injector for NoPeer {
        fn inject(&self, _: &Target, _: &str, _: &str) -> InjectOutcome {
            panic!("native owner input must never reach the peer injector")
        }
        fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn a_vanished_spawn_native_route_never_falls_back_to_peer_injection() {
        let registration: Registration = serde_json::from_value(serde_json::json!({
            "name":"lead", "agentID":"lead-id", "target":{"kind":"claude-terminal","id":"session"},
            "title":"lead", "baseURL":"https://relay.example", "registeredAt":"2026-12-06T00:00:00Z",
            "spawn":{"nodeID":"node", "nodeName":"desk", "invocationID":"inv", "harness":"claude"}
        })).unwrap();
        let delivery = crate::relay::delivery::policy::Delivery {
            id: "d".into(),
            message_id: "m".into(),
            ..Default::default()
        };
        let route = DeliveryRoute::of(&delivery).require_native();
        let observed = NoPeer.inject_spawned(&registration, &route, "owner words", &|| None);
        assert!(matches!(observed, InjectOutcome::Waiting(_)));
    }
}
