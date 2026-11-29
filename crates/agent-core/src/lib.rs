//! Core types and traits for `base-agent`.
//!
//! Handlers and middleware only ever see the channel-neutral types in this crate
//! ([`Envelope`], [`TurnContext`], [`Reply`]); channel crates translate to and from them.
//! This crate must never depend on a channel crate.

pub mod a2a;
pub mod access;
mod agent;
pub mod approval;
mod card;
mod channel;
pub mod check;
mod context;
mod error;
pub mod guard;
mod handler;
mod middleware;
pub mod notify;
mod router;
mod types;

pub use a2a::{AgentMessage, PeerAgent, TaskClient, TaskRequest, TaskState, TaskStatus};
pub use agent::{Agent, InitContext, Recorder};
pub use card::{AgentCard, Skill};
pub use channel::{Capabilities, ChannelAdapter};
pub use check::{Check, CheckStatus};
pub use context::{Command, PeerClient, TurnContext};
pub use error::{Error, Result};
pub use handler::{Handler, Ignore};
pub use middleware::{Middleware, MiddlewareStack, Next};
pub use notify::{ConversationHandle, ReminderInfo, Reminders};
pub use router::Router;

/// Timestamp type used in envelopes (UTC).
pub type Timestamp = chrono::DateTime<chrono::Utc>;
pub use access::{AccessConfig, AccessPolicy, ApprovalRule};
pub use approval::{ApprovalClient, ApprovalDecision, ApprovalHandle, ApprovalWait};
pub use guard::{GuardDecision, OutboundGuard};
pub use types::{
    AgentIdentity, Attachment, AttachmentKind, ChannelId, Content, ConversationId, Envelope,
    EventInfo, HistoryEntry, MessageId, MessageKind, Outgoing, Reaction, Reply, Sender, ThreadId,
};

/// Everything an agent implementation usually needs.
pub mod prelude {
    pub use crate::{
        Agent, AgentCard, AgentIdentity, Attachment, AttachmentKind, Capabilities, ChannelAdapter,
        ChannelId, Command, Content, ConversationId, Envelope, Error, Handler, HistoryEntry,
        Ignore, InitContext, MessageId, MessageKind, Middleware, MiddlewareStack, Next, Outgoing,
        Reply, Result, Router, Sender, Skill, ThreadId, TurnContext,
    };
    pub use crate::{AgentMessage, PeerAgent, PeerClient, TaskRequest, TaskState, TaskStatus};
    pub use crate::{ApprovalDecision, ApprovalHandle, ApprovalRule, GuardDecision, OutboundGuard};
    pub use async_trait::async_trait;
}
