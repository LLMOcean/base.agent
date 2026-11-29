use std::sync::Arc;
use std::time::Duration;

use crate::approval::{ApprovalClient, ApprovalHandle, apply_guards};
use crate::guard::OutboundGuard;
use crate::{
    AgentIdentity, Capabilities, ChannelAdapter, Content, Envelope, Error, HistoryEntry, MessageId,
    Outgoing, PeerAgent, Result, TaskClient, TaskRequest, TaskStatus,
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
    tasks: Option<Arc<dyn TaskClient>>,
    approvals: Option<Arc<dyn ApprovalClient>>,
    channels: Option<Arc<std::collections::HashMap<crate::ChannelId, Arc<dyn ChannelAdapter>>>>,
    reminders: Option<Arc<crate::Reminders>>,
    /// Messages sent directly by the handler (in order; edits update the entry). The runtime
    /// adds them to the conversation history after the handler returns.
    sent: std::sync::Mutex<Vec<(MessageId, Outgoing)>>,
    guards: Vec<Arc<dyn OutboundGuard>>,
    /// The sender's roles (set by the router from the `access:` policy).
    roles: Vec<String>,
    /// Command parsed by the router, if a command route matched.
    pub command: Option<Command>,
    /// The task, if this message is a task from another agent (set by the runtime).
    pub task: Option<TaskRequest>,
}

impl TurnContext {
    /// Create a context for one inbound message on `channel`.
    pub fn new(agent: Arc<AgentIdentity>, channel: Arc<dyn ChannelAdapter>) -> Self {
        Self {
            agent,
            channel,
            history: Vec::new(),
            tasks: None,
            approvals: None,
            channels: None,
            reminders: None,
            sent: std::sync::Mutex::default(),
            guards: Vec::new(),
            roles: Vec::new(),
            command: None,
            task: None,
        }
    }

    /// Attach outbound guards (set by the runtime).
    #[must_use]
    pub fn with_guards(mut self, guards: Vec<Arc<dyn OutboundGuard>>) -> Self {
        self.guards = guards;
        self
    }

    /// The sender's roles from the `access:` policy (e.g. `["admin", "user"]`).
    pub fn roles(&self) -> &[String] {
        &self.roles
    }

    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }

    pub(crate) fn set_roles(&mut self, roles: Vec<String>) {
        self.roles = roles;
    }

    /// Run the outbound guards; a blocked message is replaced by a placeholder.
    pub fn guard(&self, out: Outgoing) -> Outgoing {
        apply_guards(&self.guards, out)
    }

    /// Attach the approval client (set by the runtime).
    #[must_use]
    pub fn with_approvals(mut self, approvals: Arc<dyn ApprovalClient>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    /// Attach the runtime's channels (for [`conversation_on`](Self::conversation_on)).
    #[must_use]
    pub fn with_channels(
        mut self,
        channels: Arc<std::collections::HashMap<crate::ChannelId, Arc<dyn ChannelAdapter>>>,
    ) -> Self {
        self.channels = Some(channels);
        self
    }

    /// Attach the reminder store (set by the runtime when reminders are enabled).
    #[must_use]
    pub fn with_reminders(mut self, reminders: Arc<crate::Reminders>) -> Self {
        self.reminders = Some(reminders);
        self
    }

    /// Reminders, if enabled (`reminders:` config).
    pub fn reminders(&self) -> Option<&Arc<crate::Reminders>> {
        self.reminders.as_ref()
    }

    /// Send to `msg`'s conversation (and thread) later, e.g. from a reminder.
    pub fn conversation_handle(&self, msg: &Envelope) -> crate::ConversationHandle {
        crate::ConversationHandle {
            channel: Arc::clone(&self.channel),
            guards: self.guards.clone(),
            conversation: msg.conversation.clone(),
            thread: msg.thread.clone(),
        }
    }

    /// Send to `conversation` on another channel (`None` if the channel isn't running), e.g.
    /// to post a webhook summary or a handoff ticket into an operators' room.
    pub fn conversation_on(
        &self,
        channel: &crate::ChannelId,
        conversation: impl Into<crate::ConversationId>,
    ) -> Option<crate::ConversationHandle> {
        let adapter = self.channels.as_ref()?.get(channel)?;
        Some(crate::ConversationHandle {
            channel: Arc::clone(adapter),
            guards: self.guards.clone(),
            conversation: conversation.into(),
            thread: None,
        })
    }

    /// A handle to ask for human approval in `msg`'s conversation while this handler waits
    /// (see [`crate::approval`]). `None` if the runtime offers no approvals here.
    pub fn approval_handle(&self, msg: &Envelope) -> Option<ApprovalHandle> {
        self.approvals.as_ref().map(|client| ApprovalHandle {
            channel: Arc::clone(&self.channel),
            guards: self.guards.clone(),
            client: Arc::clone(client),
            msg: msg.clone(),
        })
    }

    /// Attach the task client (set by the runtime).
    #[must_use]
    pub fn with_tasks(mut self, tasks: Arc<dyn TaskClient>) -> Self {
        self.tasks = Some(tasks);
        self
    }

    /// Agents discoverable on the channel this message arrived on.
    pub async fn peers(&self) -> Result<Vec<PeerAgent>> {
        self.peer_client().peers().await
    }

    /// The first discoverable agent offering `skill`.
    pub async fn find_peer(&self, skill: &str) -> Result<Option<PeerAgent>> {
        self.peer_client().find_peer(skill).await
    }

    /// Ask `peer` (a user ID on this channel) to run `skill` with `input`; waits for the result.
    /// A failed task is returned as a [`TaskStatus`] with `state: Failed`, not as an error;
    /// errors mean the task could not be delivered or timed out.
    pub async fn request(
        &self,
        peer: &str,
        skill: &str,
        input: serde_json::Value,
        timeout: Duration,
    ) -> Result<TaskStatus> {
        self.peer_client()
            .request(peer, skill, input, timeout)
            .await
    }

    /// A cloneable handle for peer discovery and tasks on this message's channel, for code that
    /// outlives the borrow of the context (e.g. LLM tools). It cannot send chat messages.
    pub fn peer_client(&self) -> PeerClient {
        PeerClient {
            channel: self.channel.clone(),
            tasks: self.tasks.clone(),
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
        self.send(Outgoing::reply_to(msg, content)).await
    }

    /// Send an arbitrary message on the originating channel.
    pub async fn send(&self, out: Outgoing) -> Result<MessageId> {
        let out = self.guard(out);
        let id = self.channel.send(out.clone()).await?;
        self.sent_lock().push((id.clone(), out));
        Ok(id)
    }

    /// Edit a message previously sent on the originating channel (for streaming replies).
    pub async fn edit(&self, id: &MessageId, out: Outgoing) -> Result<()> {
        let out = self.guard(out);
        self.channel.edit(id, out.clone()).await?;
        if let Some(entry) = self.sent_lock().iter_mut().find(|(sent, _)| sent == id) {
            entry.1 = out;
        }
        Ok(())
    }

    /// Messages this handler sent directly, with their latest content (edits applied).
    pub fn sent_messages(&self) -> Vec<(MessageId, Outgoing)> {
        self.sent_lock().clone()
    }

    fn sent_lock(&self) -> std::sync::MutexGuard<'_, Vec<(MessageId, Outgoing)>> {
        self.sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Toggle the typing indicator in the message's conversation.
    pub async fn typing(&self, msg: &Envelope, on: bool) -> Result<()> {
        self.channel.typing(&msg.conversation, on).await
    }

    /// Download an attachment of the current message (in memory, at most `max_bytes`).
    pub async fn fetch_attachment(
        &self,
        attachment: &crate::Attachment,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        self.channel.fetch_attachment(attachment, max_bytes).await
    }
}

/// Peer discovery and agent-to-agent tasks on one channel (see [`TurnContext::peer_client`]).
#[derive(Clone)]
pub struct PeerClient {
    channel: Arc<dyn ChannelAdapter>,
    tasks: Option<Arc<dyn TaskClient>>,
}

impl PeerClient {
    /// Agents discoverable on the channel.
    pub async fn peers(&self) -> Result<Vec<PeerAgent>> {
        self.channel.peers().await
    }

    /// The first discoverable agent offering `skill`.
    pub async fn find_peer(&self, skill: &str) -> Result<Option<PeerAgent>> {
        Ok(self.peers().await?.into_iter().find(|p| p.has_skill(skill)))
    }

    /// Ask `peer` to run `skill`; see [`TurnContext::request`].
    pub async fn request(
        &self,
        peer: &str,
        skill: &str,
        input: serde_json::Value,
        timeout: Duration,
    ) -> Result<TaskStatus> {
        let tasks = self
            .tasks
            .as_ref()
            .ok_or_else(|| Error::handler("tasks are not available in this context"))?;
        tasks
            .request(&self.channel.id(), peer, skill, input, timeout)
            .await
    }
}
