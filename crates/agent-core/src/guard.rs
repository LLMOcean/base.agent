//! Outbound guardrails: checks applied to everything the agent sends (replies, streamed edits,
//! task results). Inbound checks are [`Middleware`](crate::Middleware).

use crate::Outgoing;

/// What a guard decided about an outgoing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardDecision {
    /// Send it (possibly modified in place, e.g. redacted).
    Allow,
    /// Don't send it; a placeholder is sent instead. The reason is logged (keep it free of
    /// message content).
    Block(String),
}

/// Text sent in place of a blocked message.
pub const WITHHELD_TEXT: &str = "⚠️ This response was withheld by policy.";

/// Checks (and may modify) outgoing messages. Runs synchronously on every send and edit, so
/// keep it fast.
pub trait OutboundGuard: Send + Sync {
    fn check(&self, out: &mut Outgoing) -> GuardDecision;
}
