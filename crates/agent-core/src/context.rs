use std::sync::Arc;

use crate::{
    AgentIdentity, Capabilities, ChannelAdapter, Content, Envelope, HistoryEntry, MessageId,
    Outgoing, Result,
};

/// A parsed command, set by the [`Router`](crate::Router) when a command route matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// Command name without prefix, e.g. `echo` for `!echo hi`.
    pub name: String,
    /// Everything after the command name, trimmed.
    pub args: String,
}

/// Per-message context passed to middleware and handlers.
pub struct TurnContext {
    agent: Arc<AgentIdentity>,
    channel: Arc<dyn ChannelAdapter>,
    history: Vec<HistoryEntry>,
    /// Command parsed by the router, if a command route matched.
    pub command: Option<Command>,
}

impl TurnContext {
    /// Create a context for one inbound message on `channel`.
    pub fn new(agent: Arc<AgentIdentity>, channel: Arc<dyn ChannelAdapter>) -> Self {
        Self {
            agent,
            channel,
            history: Vec::new(),
            command: None,
        }
    }

    /// Attach the conversation's recent history (set by the runtime).
    #[must_use]
    pub fn with_history(mut self, history: Vec<HistoryEntry>) -> Self {
        self.history = history;
        self
    }

    /// Recent messages in this conversation, oldest first, excluding the current message.
    /// Ephemeral: bounded by the `context:` config and lost on restart.
    pub fn history(&self) -> &[HistoryEntry] {
        &self.history
    }

    /// The agent's identity.
    pub fn agent(&self) -> &AgentIdentity {
        &self.agent
    }

    /// Capabilities of the channel the message arrived on.
    pub fn capabilities(&self) -> Capabilities {
        self.channel.capabilities()
    }

    /// Send a reply immediately (e.g. progress messages), in addition to the handler's [`Reply`](crate::Reply).
    pub async fn send_reply(&self, msg: &Envelope, content: Content) -> Result<MessageId> {
        self.channel.send(Outgoing::reply_to(msg, content)).await
    }

    /// Send an arbitrary message on the originating channel.
    pub async fn send(&self, out: Outgoing) -> Result<MessageId> {
        self.channel.send(out).await
    }

    /// Edit a message previously sent on the originating channel (for streaming replies).
    pub async fn edit(&self, id: &MessageId, out: Outgoing) -> Result<()> {
        self.channel.edit(id, out).await
    }

    /// Toggle the typing indicator in the message's conversation.
    pub async fn typing(&self, msg: &Envelope, on: bool) -> Result<()> {
        self.channel.typing(&msg.conversation, on).await
    }
}
