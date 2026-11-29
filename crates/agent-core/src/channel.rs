use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{ChannelId, ConversationId, Envelope, Error, MessageId, Outgoing, PeerAgent, Result};

/// What a channel supports, so replies can degrade gracefully.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Capabilities {
    pub threads: bool,
    pub edits: bool,
    pub reactions: bool,
    pub markdown: bool,
    pub typing: bool,
    /// Maximum message length in characters, if limited.
    pub max_len: Option<usize>,
}

impl Capabilities {
    /// Plain text only, no extra features.
    pub fn plain() -> Self {
        Self::default()
    }
}

/// A messaging platform connection.
///
/// One adapter instance per channel per agent process. Adapters own platform details:
/// authentication, signature verification, formatting, reconnects, rate limits.
#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    /// Channel ID used in [`Envelope::channel`].
    fn id(&self) -> ChannelId;

    /// Features this channel supports.
    fn capabilities(&self) -> Capabilities;

    /// Connect and authenticate. Called once by the runtime before [`run`](Self::run), so
    /// bad credentials fail fast at startup. Default: nothing to do.
    async fn connect(&self) -> Result<()> {
        Ok(())
    }

    /// Whether the channel is currently able to receive and send (used by `/readyz`).
    /// Default: always ready.
    fn is_ready(&self) -> bool {
        true
    }

    /// The agent's own user ID on this channel, once connected (e.g. `@echo-agent:example.org`).
    /// The runtime adds it to the agent identity for loop protection and mention detection.
    fn user_id(&self) -> Option<String> {
        None
    }

    /// Receive messages and forward them to `tx` until `shutdown` is cancelled or the
    /// source ends. Returning `Ok(())` means the channel finished cleanly.
    async fn run(&self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) -> Result<()>;

    /// Send a message; returns the platform message ID.
    async fn send(&self, out: Outgoing) -> Result<MessageId>;

    /// Edit a previously sent message. Default: unsupported, sends nothing.
    async fn edit(&self, _id: &MessageId, _out: Outgoing) -> Result<()> {
        Ok(())
    }

    /// Publish the agent's card so peers can discover it (Matrix: registry room state).
    /// Called by the runtime after the agent is initialized. Default: not supported, no-op.
    async fn publish_card(&self, _card: &serde_json::Value) -> Result<()> {
        Ok(())
    }

    /// Other agents discoverable on this channel. Default: none.
    async fn peers(&self) -> Result<Vec<PeerAgent>> {
        Ok(Vec::new())
    }

    /// A private conversation with `user_id` (get or create), for sending tasks.
    async fn direct_conversation(&self, _user_id: &str) -> Result<ConversationId> {
        Err(Error::channel(
            self.id().as_str(),
            "direct conversations are not supported",
        ))
    }

    /// Download an attachment of an inbound message (in memory; never stored), refusing more
    /// than `max_bytes`. Default: unsupported.
    async fn fetch_attachment(
        &self,
        _attachment: &crate::Attachment,
        _max_bytes: u64,
    ) -> Result<Vec<u8>> {
        Err(Error::channel(
            self.id().as_str(),
            "attachments are not supported",
        ))
    }

    /// Show or hide a typing indicator. Default: no-op.
    async fn typing(&self, _conversation: &ConversationId, _on: bool) -> Result<()> {
        Ok(())
    }
}
