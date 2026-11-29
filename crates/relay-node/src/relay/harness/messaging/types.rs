//! Message intents, payloads, framing policies, and capability reports shared
//! across [`super::MessagingHarness`] runtimes.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// The five messaging primitives a [`super::MessagingHarness`] can fulfill.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Wake,
    QueueNextMessage,
    Interrupt,
    PreNextToolUse,
    AtASpecificTime,
}

impl MessageKind {
    /// Human-readable label used in capability refusals.
    pub fn label(self) -> &'static str {
        match self {
            MessageKind::Wake => "wake",
            MessageKind::QueueNextMessage => "queue_next_message",
            MessageKind::Interrupt => "interrupt",
            MessageKind::PreNextToolUse => "pre_next_tool_use",
            MessageKind::AtASpecificTime => "at_a_specific_time",
        }
    }
}

/// Whether peer-framed delivery (such as Claude Code's cross-session inbox
/// wrapper and consent gate) is acceptable for a send.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FramingPolicy {
    /// Require a non-peer injection path (native user turn, hook, or channel).
    NonPeerOnly,
    /// Prefer a non-peer path when available, falling back to peer-framed delivery.
    #[default]
    PreferNonPeer,
    /// Accept any delivery framing the harness supports.
    Any,
}

/// How a [`MessageKind::PreNextToolUse`] message should influence the pending tool call.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PreToolAction {
    /// Allow the tool to run while injecting the message as additional context.
    #[default]
    InjectContext,
    /// Deny the tool call and present the message as the reason so the agent redirects.
    DenyAndRedirect,
}

/// One of the four immediate (non-scheduled) delivery intents.
///
/// Separated from [`MessageIntent`] so [`MessageIntent::AtASpecificTime`] can
/// never recursively nest another scheduled intent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImmediateIntent {
    Wake {
        #[serde(default)]
        framing: FramingPolicy,
    },
    QueueNextMessage {
        #[serde(default)]
        framing: FramingPolicy,
    },
    Interrupt,
    PreNextToolUse {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_matcher: Option<String>,
        #[serde(default)]
        action: PreToolAction,
    },
}

impl ImmediateIntent {
    pub fn kind(&self) -> MessageKind {
        match self {
            ImmediateIntent::Wake { .. } => MessageKind::Wake,
            ImmediateIntent::QueueNextMessage { .. } => MessageKind::QueueNextMessage,
            ImmediateIntent::Interrupt => MessageKind::Interrupt,
            ImmediateIntent::PreNextToolUse { .. } => MessageKind::PreNextToolUse,
        }
    }

    pub fn framing(&self) -> Option<FramingPolicy> {
        match self {
            ImmediateIntent::Wake { framing } | ImmediateIntent::QueueNextMessage { framing } => {
                Some(*framing)
            }
            ImmediateIntent::Interrupt | ImmediateIntent::PreNextToolUse { .. } => None,
        }
    }
}

/// The delivery intent for an [`OutboundMessage`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageIntent {
    Wake {
        #[serde(default)]
        framing: FramingPolicy,
    },
    QueueNextMessage {
        #[serde(default)]
        framing: FramingPolicy,
    },
    Interrupt,
    PreNextToolUse {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_matcher: Option<String>,
        #[serde(default)]
        action: PreToolAction,
    },
    AtASpecificTime {
        /// Target wall-clock delivery time as Unix epoch milliseconds.
        deliver_at_ms: i64,
        /// The delivery intent to execute once `deliver_at_ms` arrives.
        then: ImmediateIntent,
    },
}

impl MessageIntent {
    pub fn kind(&self) -> MessageKind {
        match self {
            MessageIntent::Wake { .. } => MessageKind::Wake,
            MessageIntent::QueueNextMessage { .. } => MessageKind::QueueNextMessage,
            MessageIntent::Interrupt => MessageKind::Interrupt,
            MessageIntent::PreNextToolUse { .. } => MessageKind::PreNextToolUse,
            MessageIntent::AtASpecificTime { .. } => MessageKind::AtASpecificTime,
        }
    }

    pub fn framing(&self) -> Option<FramingPolicy> {
        match self {
            MessageIntent::Wake { framing } | MessageIntent::QueueNextMessage { framing } => {
                Some(*framing)
            }
            MessageIntent::Interrupt | MessageIntent::PreNextToolUse { .. } => None,
            MessageIntent::AtASpecificTime { then, .. } => then.framing(),
        }
    }

    pub fn from_immediate(intent: ImmediateIntent) -> MessageIntent {
        match intent {
            ImmediateIntent::Wake { framing } => MessageIntent::Wake { framing },
            ImmediateIntent::QueueNextMessage { framing } => {
                MessageIntent::QueueNextMessage { framing }
            }
            ImmediateIntent::Interrupt => MessageIntent::Interrupt,
            ImmediateIntent::PreNextToolUse {
                tool_matcher,
                action,
            } => MessageIntent::PreNextToolUse {
                tool_matcher,
                action,
            },
        }
    }

    pub fn into_immediate(self) -> Option<ImmediateIntent> {
        match self {
            MessageIntent::Wake { framing } => Some(ImmediateIntent::Wake { framing }),
            MessageIntent::QueueNextMessage { framing } => {
                Some(ImmediateIntent::QueueNextMessage { framing })
            }
            MessageIntent::Interrupt => Some(ImmediateIntent::Interrupt),
            MessageIntent::PreNextToolUse {
                tool_matcher,
                action,
            } => Some(ImmediateIntent::PreNextToolUse {
                tool_matcher,
                action,
            }),
            MessageIntent::AtASpecificTime { .. } => None,
        }
    }
}

/// Message content and idempotency identity carried by an [`OutboundMessage`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MessagePayload {
    /// Stable identifier for deduplication and receipts.
    pub id: String,
    /// Message text to deliver to the session.
    pub text: String,
}

/// A message together with how and when it should be delivered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OutboundMessage {
    pub payload: MessagePayload,
    pub intent: MessageIntent,
}

/// How a runtime fulfills one [`MessageKind`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeliverySupport {
    /// Supported directly with non-peer framing.
    Native { mechanism: Cow<'static, str> },
    /// Supported through the harness's peer-messaging channel and consent policy.
    PeerFramed { mechanism: Cow<'static, str> },
    /// Approximated at the nearest harness seam (for example, aborting at the next tool call).
    Emulated { mechanism: Cow<'static, str> },
    /// Unavailable on this runtime, with a user-safe explanation.
    Unsupported { reason: Cow<'static, str> },
}

impl DeliverySupport {
    pub fn native(mechanism: impl Into<Cow<'static, str>>) -> Self {
        Self::Native {
            mechanism: mechanism.into(),
        }
    }

    pub fn peer_framed(mechanism: impl Into<Cow<'static, str>>) -> Self {
        Self::PeerFramed {
            mechanism: mechanism.into(),
        }
    }

    pub fn emulated(mechanism: impl Into<Cow<'static, str>>) -> Self {
        Self::Emulated {
            mechanism: mechanism.into(),
        }
    }

    pub fn unsupported(reason: impl Into<Cow<'static, str>>) -> Self {
        Self::Unsupported {
            reason: reason.into(),
        }
    }

    pub fn is_supported(&self) -> bool {
        !matches!(self, Self::Unsupported { .. })
    }

    pub fn is_non_peer(&self) -> bool {
        matches!(self, Self::Native { .. } | Self::Emulated { .. })
    }

    pub fn satisfies(&self, framing: FramingPolicy) -> bool {
        match framing {
            FramingPolicy::NonPeerOnly => self.is_non_peer(),
            FramingPolicy::PreferNonPeer | FramingPolicy::Any => self.is_supported(),
        }
    }

    /// Returns a refusal reason when `self` cannot satisfy `kind` under `framing`.
    pub fn refusal_reason(
        &self,
        kind: MessageKind,
        framing: Option<FramingPolicy>,
    ) -> Option<String> {
        match self {
            Self::Unsupported { reason } => Some(reason.to_string()),
            Self::PeerFramed { .. } if framing == Some(FramingPolicy::NonPeerOnly) => {
                Some(format!(
                    "{} is only available via peer-framed delivery on this runtime",
                    kind.label()
                ))
            }
            _ => None,
        }
    }
}

/// Honest per-target capability report across all five [`MessageKind`]s.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MessagingCapabilities {
    pub wake: DeliverySupport,
    pub queue_next_message: DeliverySupport,
    pub interrupt: DeliverySupport,
    pub pre_next_tool_use: DeliverySupport,
    pub at_a_specific_time: DeliverySupport,
}

impl MessagingCapabilities {
    /// Baseline where every primitive starts unsupported with `reason`.
    pub fn all_unsupported(reason: impl Into<Cow<'static, str>>) -> Self {
        let reason = reason.into();
        Self {
            wake: DeliverySupport::unsupported(reason.clone()),
            queue_next_message: DeliverySupport::unsupported(reason.clone()),
            interrupt: DeliverySupport::unsupported(reason.clone()),
            pre_next_tool_use: DeliverySupport::unsupported(reason.clone()),
            at_a_specific_time: DeliverySupport::unsupported(reason),
        }
    }

    pub fn support_for(&self, kind: MessageKind) -> &DeliverySupport {
        match kind {
            MessageKind::Wake => &self.wake,
            MessageKind::QueueNextMessage => &self.queue_next_message,
            MessageKind::Interrupt => &self.interrupt,
            MessageKind::PreNextToolUse => &self.pre_next_tool_use,
            MessageKind::AtASpecificTime => &self.at_a_specific_time,
        }
    }

    /// Whether at least one immediate delivery mode is available.
    pub fn any_immediate_supported(&self) -> bool {
        self.wake.is_supported()
            || self.queue_next_message.is_supported()
            || self.interrupt.is_supported()
            || self.pre_next_tool_use.is_supported()
    }

    /// Upgrades `at_a_specific_time` to daemon-backed scheduling when the
    /// harness has no native scheduler of its own and supports at least one
    /// immediate delivery mode.
    pub fn with_daemon_scheduler(mut self, mechanism: impl Into<Cow<'static, str>>) -> Self {
        if !self.at_a_specific_time.is_supported() && self.any_immediate_supported() {
            self.at_a_specific_time = DeliverySupport::native(mechanism);
        }
        self
    }
}
