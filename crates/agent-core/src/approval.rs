//! Human approval of an action while a handler waits for it (e.g. an LLM tool call).
//!
//! The handler posts a request with an [`ApprovalHandle`] and awaits the decision. Decisions
//! (reactions ✅/❌ on the request, or `!approve <id>` / `!deny <id>`) are delivered by the
//! runtime straight to the waiting handler — not through the conversation's worker, which is
//! busy running that handler. Same rules as command approvals: approver roles from the
//! `access:` policy, no self-approval unless allowed, expiry. In memory only.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::access::ApprovalRule;
use crate::guard::{GuardDecision, OutboundGuard, WITHHELD_TEXT};
use crate::{ChannelAdapter, ChannelId, Content, Envelope, MessageId, Outgoing, Result};

/// Reaction keys (emoji, or platform emoji names) that approve / deny a request.
const APPROVE_KEYS: &[&str] = &[
    "✅",
    "✔️",
    "✔",
    "👍",
    "white_check_mark",
    "heavy_check_mark",
    "+1",
    "thumbsup",
];
const DENY_KEYS: &[&str] = &["❌", "✖️", "👎", "x", "-1", "thumbsdown", "no_entry"];

/// `Some(true)` for an approving reaction key, `Some(false)` for a denying one.
pub fn approval_key(key: &str) -> Option<bool> {
    if APPROVE_KEYS.contains(&key) {
        Some(true)
    } else if DENY_KEYS.contains(&key) {
        Some(false)
    } else {
        None
    }
}

/// The outcome of an approval request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// Approved by this user.
    Approved(String),
    /// Denied by this user.
    Denied(String),
    Expired,
}

/// A pending request, as the runtime sees it.
#[derive(Debug, Clone)]
pub struct ApprovalWait {
    /// Short ID for `!approve <id>`.
    pub id: String,
    pub channel: ChannelId,
    /// The request message; reactions on it decide.
    pub prompt: MessageId,
    /// Who asked (may not approve unless `rule.allow_self`).
    pub requester: String,
    pub rule: ApprovalRule,
}

/// Delivers decisions to waiting handlers (implemented by the runtime).
#[async_trait]
pub trait ApprovalClient: Send + Sync {
    /// Wait for a decision on `wait` (up to `wait.rule.timeout_secs`).
    async fn wait(&self, wait: ApprovalWait) -> Result<ApprovalDecision>;
}

/// Ask for approval in the conversation of one message. Cloneable, so it can be handed to code
/// that outlives the turn context's borrow (LLM tools). Messages go through the outbound guards.
#[derive(Clone)]
pub struct ApprovalHandle {
    pub(crate) channel: Arc<dyn ChannelAdapter>,
    pub(crate) guards: Vec<Arc<dyn OutboundGuard>>,
    pub(crate) client: Arc<dyn ApprovalClient>,
    pub(crate) msg: Envelope,
}

impl ApprovalHandle {
    /// Post "🔐 `what` requested by … needs approval" and wait for the decision. A short
    /// follow-up message announces it. `what` is shown in the chat (keep it short); it is not
    /// logged.
    pub async fn request(&self, what: &str, rule: &ApprovalRule) -> Result<ApprovalDecision> {
        let id = short_id();
        let who = display(&self.msg);
        let minutes = rule.timeout_secs.div_ceil(60);
        let text = format!(
            "🔐 {what} requested by {who} needs approval ({}). React ✅ to approve or ❌ to \
             deny, or reply `!approve {id}` / `!deny {id}`. Expires in {minutes} min.",
            rule.approvers.join(", "),
        );
        let prompt = self.send(&text).await?;
        audit(&self.msg, "approval_requested", &id);
        let decision = self
            .client
            .wait(ApprovalWait {
                id: id.clone(),
                channel: self.msg.channel.clone(),
                prompt,
                requester: self.msg.sender.id.clone(),
                rule: rule.clone(),
            })
            .await?;
        let (event, note) = match &decision {
            ApprovalDecision::Approved(by) => ("approval_granted", format!("✅ Approved by {by}.")),
            ApprovalDecision::Denied(by) => ("approval_denied", format!("❌ Denied by {by}.")),
            ApprovalDecision::Expired => ("approval_expired", format!("⌛ Request {id} expired.")),
        };
        audit(&self.msg, event, &id);
        if let Err(e) = self.send(&note).await {
            tracing::warn!(error = %e, "posting the approval outcome failed");
        }
        Ok(decision)
    }

    async fn send(&self, text: &str) -> Result<MessageId> {
        let out = Outgoing::reply_to(&self.msg, Content::markdown(text, text));
        self.channel.send(apply_guards(&self.guards, out)).await
    }
}

/// Run the outbound guards; a blocked message is replaced by a placeholder.
pub(crate) fn apply_guards(guards: &[Arc<dyn OutboundGuard>], mut out: Outgoing) -> Outgoing {
    for guard in guards {
        if let GuardDecision::Block(reason) = guard.check(&mut out) {
            tracing::warn!(target: "audit", event = "outbound_blocked", reason, "message withheld");
            out.content = Content::text(WITHHELD_TEXT);
            break;
        }
    }
    out
}

pub(crate) fn display(msg: &Envelope) -> String {
    msg.sender
        .display_name
        .clone()
        .unwrap_or_else(|| msg.sender.id.clone())
}

pub(crate) fn short_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    let n = (u64::from(nanos) << 8) ^ COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:06x}", n & 0xff_ffff)
}

/// Metadata-only audit event (target `audit`).
pub(crate) fn audit(msg: &Envelope, event: &str, what: &str) {
    tracing::info!(
        target: "audit",
        event,
        what,
        channel = %msg.channel,
        sender = %msg.sender.id,
        conversation = %msg.conversation,
        "access"
    );
}

/// How long an approval may take at most, from its rule.
pub fn approval_timeout(rule: &ApprovalRule) -> Duration {
    Duration::from_secs(rule.timeout_secs.max(1))
}
