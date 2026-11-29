use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_core::{
    Capabilities, ChannelAdapter, ChannelId, ConversationId, Envelope, Error, MessageId, Outgoing,
    PeerAgent, Result,
};
use async_trait::async_trait;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// In-memory channel for tests. Messages are injected through a [`MemoryHandle`]; replies are
/// captured there. Stops when every handle is dropped or on shutdown.
pub struct MemoryChannel {
    id: ChannelId,
    capabilities: Capabilities,
    inbound: Mutex<Option<mpsc::Receiver<Envelope>>>,
    outbound: mpsc::UnboundedSender<Outgoing>,
    next_id: AtomicU64,
    peers: std::sync::Mutex<Vec<PeerAgent>>,
    card: std::sync::Mutex<Option<serde_json::Value>>,
    edits: std::sync::Mutex<Vec<(MessageId, Outgoing)>>,
}

/// Test-side handle of a [`MemoryChannel`].
pub struct MemoryHandle {
    inbound: mpsc::Sender<Envelope>,
    outbound: mpsc::UnboundedReceiver<Outgoing>,
}

impl MemoryChannel {
    /// Create a channel with the given ID and plain capabilities.
    pub fn new(id: impl Into<ChannelId>) -> (Arc<Self>, MemoryHandle) {
        Self::with_capabilities(id, Capabilities::plain())
    }

    /// Create a channel with custom capabilities.
    pub fn with_capabilities(
        id: impl Into<ChannelId>,
        capabilities: Capabilities,
    ) -> (Arc<Self>, MemoryHandle) {
        let (in_tx, in_rx) = mpsc::channel(64);
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let channel = Arc::new(Self {
            id: id.into(),
            capabilities,
            inbound: Mutex::new(Some(in_rx)),
            outbound: out_tx,
            next_id: AtomicU64::new(1),
            peers: Default::default(),
            card: Default::default(),
            edits: Default::default(),
        });
        let handle = MemoryHandle {
            inbound: in_tx,
            outbound: out_rx,
        };
        (channel, handle)
    }
}

impl MemoryChannel {
    /// Agents that [`ChannelAdapter::peers`] reports.
    pub fn set_peers(&self, peers: Vec<PeerAgent>) {
        *self
            .peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = peers;
    }

    /// The card the runtime published, if any.
    pub fn published_card(&self) -> Option<serde_json::Value> {
        self.card
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Edits made so far, in order (only with `Capabilities::edits`).
    pub fn edits(&self) -> Vec<(MessageId, Outgoing)> {
        self.edits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Conversation ID used for direct conversations with `user_id`.
    pub fn dm(user_id: &str) -> ConversationId {
        ConversationId(format!("dm:{user_id}"))
    }
}

#[async_trait]
impl ChannelAdapter for MemoryChannel {
    fn id(&self) -> ChannelId {
        self.id.clone()
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    async fn run(&self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) -> Result<()> {
        let mut rx = self
            .inbound
            .lock()
            .await
            .take()
            .ok_or_else(|| Error::channel(self.id.as_str(), "already running"))?;
        loop {
            let env = tokio::select! {
                () = shutdown.cancelled() => break,
                env = rx.recv() => env,
            };
            let Some(env) = env else { break };
            if tx.send(env).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn publish_card(&self, card: &serde_json::Value) -> Result<()> {
        *self
            .card
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(card.clone());
        Ok(())
    }

    async fn peers(&self) -> Result<Vec<PeerAgent>> {
        Ok(self
            .peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }

    async fn edit(&self, id: &MessageId, out: Outgoing) -> Result<()> {
        self.edits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id.clone(), out));
        Ok(())
    }

    async fn direct_conversation(&self, user_id: &str) -> Result<ConversationId> {
        Ok(Self::dm(user_id))
    }

    /// Inline attachments (`source: {"data": "<base64>"}`), as NATS carries them.
    async fn fetch_attachment(
        &self,
        attachment: &agent_core::Attachment,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        use base64::Engine;
        let data = attachment.source["data"]
            .as_str()
            .ok_or_else(|| Error::channel(self.id.as_str(), "not an inline attachment"))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| Error::channel(self.id.as_str(), e))?;
        if bytes.len() as u64 > max_bytes {
            return Err(Error::channel(self.id.as_str(), "attachment too large"));
        }
        Ok(bytes)
    }

    async fn send(&self, out: Outgoing) -> Result<MessageId> {
        self.outbound
            .send(out)
            .map_err(|_| Error::channel(self.id.as_str(), "test handle dropped"))?;
        Ok(MessageId(format!(
            "mem-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed)
        )))
    }
}

impl MemoryHandle {
    /// Inject an inbound message.
    pub async fn inject(&self, env: Envelope) {
        // Ignored error: the channel stopped, which the test will notice via `recv`.
        let _ = self.inbound.send(env).await;
    }

    /// Wait for the next outgoing message; `None` once the channel is gone.
    pub async fn recv(&mut self) -> Option<Outgoing> {
        self.outbound.recv().await
    }

    /// Return an outgoing message if one is already queued.
    pub fn try_recv(&mut self) -> Option<Outgoing> {
        self.outbound.try_recv().ok()
    }

    /// Stop injecting; the channel's `run` returns after draining.
    pub fn close_inbound(&mut self) {
        let (tx, _) = mpsc::channel(1);
        self.inbound = tx;
    }
}
