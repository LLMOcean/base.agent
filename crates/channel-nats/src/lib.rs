//! NATS channel adapter.
//!
//! - Each agent has an **inbox** subject `<subject_prefix>.<name>.inbox`; messages there are
//!   direct messages. `subscriptions` adds shared subjects (group conversations).
//! - Messages are JSON ([`WireMessage`], documented in `docs/PROTOCOL.md`). A message's
//!   conversation is its `reply_to` subject (or the subject it arrived on).
//! - `jetstream: true` reads the inbox through a durable JetStream consumer: messages sent
//!   while the agent is offline are delivered after restart (acked after hand-off; redeliveries
//!   are dropped by the runtime's dedupe).
//! - Discovery: agent cards in a JetStream KV bucket (`registry_bucket`), refreshed while the
//!   agent runs and expiring when it stops.

mod wire;

pub use wire::WireMessage;

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use agent_core::{
    AgentCard, Capabilities, ChannelAdapter, ChannelId, ConversationId, Envelope, Error, MessageId,
    Outgoing, PeerAgent, Result,
};
use async_nats::jetstream;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::{OnceCell, mpsc};
use tokio_util::sync::CancellationToken;

/// Channel ID of the NATS adapter.
pub const NATS_CHANNEL: &str = "nats";

fn err(e: impl std::fmt::Display) -> Error {
    Error::channel(NATS_CHANNEL, e)
}

/// `channels.nats:` config section. Secrets via env (`BASE_AGENT__CHANNELS__NATS__TOKEN`, ...).
#[derive(Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct NatsConfig {
    pub enabled: bool,
    /// Server URL(s), comma-separated.
    pub url: String,
    pub token: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    /// The agent's NATS name (its user ID here and part of its inbox). Default: agent ID.
    pub name: Option<String>,
    pub subject_prefix: String,
    /// Extra subjects to listen on (group conversations; the agent answers when mentioned).
    pub subscriptions: Vec<String>,
    /// Read the inbox through a durable JetStream consumer.
    pub jetstream: bool,
    /// JetStream stream capturing `<prefix>.*.inbox` (created if missing).
    pub stream: String,
    /// KV bucket for agent cards (created if missing). Unset: no discovery.
    pub registry_bucket: Option<String>,
}

impl Default for NatsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: "nats://localhost:4222".into(),
            token: None,
            user: None,
            password: None,
            name: None,
            subject_prefix: "agents".into(),
            subscriptions: Vec::new(),
            jetstream: false,
            stream: "AGENT_INBOXES".into(),
            registry_bucket: None,
        }
    }
}

impl std::fmt::Debug for NatsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NatsConfig")
            .field("enabled", &self.enabled)
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("name", &self.name)
            .field("subject_prefix", &self.subject_prefix)
            .field("subscriptions", &self.subscriptions)
            .field("jetstream", &self.jetstream)
            .field("registry_bucket", &self.registry_bucket)
            .finish()
    }
}

/// How long a card lives in the registry without a refresh.
const CARD_TTL: Duration = Duration::from_secs(120);
const CARD_REFRESH: Duration = Duration::from_secs(30);

pub struct NatsChannel {
    config: NatsConfig,
    name: String,
    client: OnceCell<async_nats::Client>,
    card: Mutex<Option<serde_json::Value>>,
    /// Subscriptions (and the JetStream consumer) are active.
    listening: std::sync::atomic::AtomicBool,
}

impl NatsChannel {
    /// `default_name` (usually the agent ID) is used when `name` isn't configured.
    pub fn new(config: NatsConfig, default_name: &str) -> Result<Self> {
        let name = config
            .name
            .clone()
            .unwrap_or_else(|| default_name.to_owned());
        if name.is_empty() || name.contains(['.', '*', '>', ' ']) {
            return Err(Error::Config(format!(
                "channels.nats.name `{name}` must be non-empty without '.', '*', '>' or spaces"
            )));
        }
        Ok(Self {
            config,
            name,
            client: OnceCell::new(),
            card: Mutex::new(None),
            listening: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The inbox subject of `name`.
    pub fn inbox_of(prefix: &str, name: &str) -> String {
        format!("{prefix}.{name}.inbox")
    }

    fn inbox(&self) -> String {
        Self::inbox_of(&self.config.subject_prefix, &self.name)
    }

    fn client(&self) -> Result<&async_nats::Client> {
        self.client.get().ok_or_else(|| err("not connected"))
    }

    async fn registry(&self) -> Result<Option<jetstream::kv::Store>> {
        let Some(bucket) = &self.config.registry_bucket else {
            return Ok(None);
        };
        let js = jetstream::new(self.client()?.clone());
        if let Ok(store) = js.get_key_value(bucket).await {
            return Ok(Some(store));
        }
        let store = js
            .create_key_value(jetstream::kv::Config {
                bucket: bucket.clone(),
                description: "base-agent agent cards".into(),
                history: 1,
                max_age: CARD_TTL,
                ..Default::default()
            })
            .await
            .map_err(err)?;
        Ok(Some(store))
    }

    async fn put_card(&self) -> Result<()> {
        let card = self
            .card
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let (Some(card), Some(store)) = (card, self.registry().await?) {
            store
                .put(&self.name, card.to_string().into())
                .await
                .map_err(err)?;
        }
        Ok(())
    }

    /// Forward one raw NATS message; returns `false` if the runtime is gone.
    async fn forward(
        &self,
        subject: &str,
        reply: Option<&str>,
        payload: &[u8],
        tx: &mpsc::Sender<Envelope>,
    ) -> bool {
        let wire: WireMessage = match serde_json::from_slice(payload) {
            Ok(w) => w,
            Err(e) => {
                tracing::debug!(subject, error = %e, "ignoring non-JSON NATS message");
                return true;
            }
        };
        if wire.from == self.name {
            return true; // our own message on a shared subject
        }
        let env = wire.into_envelope(subject, reply, &self.inbox());
        tx.send(env).await.is_ok()
    }
}

#[async_trait]
impl ChannelAdapter for NatsChannel {
    fn id(&self) -> ChannelId {
        NATS_CHANNEL.into()
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::plain();
        caps.threads = true;
        caps.markdown = true;
        caps.reactions = true;
        caps.max_len = Some(512 * 1024);
        caps
    }

    fn user_id(&self) -> Option<String> {
        Some(self.name.clone())
    }

    /// Connected *and* subscribed: core NATS drops messages nobody is subscribed to yet.
    fn is_ready(&self) -> bool {
        self.listening.load(std::sync::atomic::Ordering::Acquire)
            && self
                .client
                .get()
                .is_some_and(|c| c.connection_state() == async_nats::connection::State::Connected)
    }

    async fn connect(&self) -> Result<()> {
        let cfg = &self.config;
        let mut options = async_nats::ConnectOptions::new()
            .name(format!("base-agent/{}", self.name))
            .retry_on_initial_connect();
        if let Some(token) = &cfg.token {
            options = options.token(token.clone());
        }
        if let (Some(user), Some(password)) = (&cfg.user, &cfg.password) {
            options = options.user_and_password(user.clone(), password.clone());
        }
        let urls: Vec<&str> = cfg.url.split(',').map(str::trim).collect();
        let client = tokio::time::timeout(Duration::from_secs(30), options.connect(urls))
            .await
            .map_err(|_| err(format!("timed out connecting to {}", cfg.url)))?
            .map_err(err)?;
        tracing::info!(url = %cfg.url, inbox = %self.inbox(), "nats connected");
        self.client
            .set(client)
            .map_err(|_| err("connect() called twice"))?;
        Ok(())
    }

    async fn run(&self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) -> Result<()> {
        let client = self.client()?.clone();

        // Group subjects: core subscriptions.
        let mut subjects = self.config.subscriptions.clone();
        if !self.config.jetstream {
            subjects.push(self.inbox());
        }
        let mut merged = futures_util::stream::SelectAll::new();
        for subject in &subjects {
            merged.push(client.subscribe(subject.clone()).await.map_err(err)?);
        }

        // Inbox through JetStream (durable: survives restarts).
        let mut durable = None;
        if self.config.jetstream {
            let js = jetstream::new(client.clone());
            let stream = js
                .get_or_create_stream(jetstream::stream::Config {
                    name: self.config.stream.clone(),
                    subjects: vec![format!("{}.*.inbox", self.config.subject_prefix)],
                    max_age: Duration::from_secs(7 * 24 * 3600),
                    ..Default::default()
                })
                .await
                .map_err(err)?;
            let consumer: jetstream::consumer::PullConsumer = stream
                .get_or_create_consumer(
                    &self.name,
                    jetstream::consumer::pull::Config {
                        durable_name: Some(self.name.clone()),
                        filter_subject: self.inbox(),
                        ..Default::default()
                    },
                )
                .await
                .map_err(err)?;
            durable = Some(consumer.messages().await.map_err(err)?);
        }

        client.flush().await.map_err(err)?; // subscriptions are registered on the server
        self.listening
            .store(true, std::sync::atomic::Ordering::Release);
        tracing::info!(subjects = ?subjects, jetstream = self.config.jetstream, "nats listening");

        // Keep the registry entry fresh while running (it expires after CARD_TTL).
        let mut refresh = tokio::time::interval(CARD_REFRESH);
        refresh.tick().await;

        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = refresh.tick(), if self.config.registry_bucket.is_some() => {
                    if let Err(e) = self.put_card().await {
                        tracing::warn!(error = %e, "refreshing agent card failed");
                    }
                }
                Some(msg) = merged.next(), if !subjects.is_empty() => {
                    let reply = msg.reply.as_ref().map(|r| r.as_str());
                    if !self.forward(msg.subject.as_str(), reply, &msg.payload, &tx).await {
                        break;
                    }
                }
                Some(msg) = async { match durable.as_mut() { Some(d) => d.next().await, None => None } }, if durable.is_some() => {
                    let msg = match msg {
                        Ok(m) => m,
                        Err(e) => { tracing::warn!(error = %e, "jetstream receive failed"); continue; }
                    };
                    let reply = msg.reply.as_ref().map(|r| r.as_str());
                    let alive = self.forward(msg.subject.as_str(), reply, &msg.payload, &tx).await;
                    if let Err(e) = msg.ack().await {
                        tracing::warn!(error = %e, "jetstream ack failed");
                    }
                    if !alive { break; }
                }
            }
        }
        self.listening
            .store(false, std::sync::atomic::Ordering::Release);
        // Withdraw the card so peers stop seeing this agent.
        if let Ok(Some(store)) = self.registry().await {
            let _ = store.delete(&self.name).await;
        }
        Ok(())
    }

    async fn fetch_attachment(
        &self,
        attachment: &agent_core::Attachment,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        use base64::Engine;
        let data = attachment.source["data"]
            .as_str()
            .ok_or_else(|| Error::channel(NATS_CHANNEL, "not an inline NATS attachment"))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| Error::channel(NATS_CHANNEL, format!("attachment: {e}")))?;
        if bytes.len() as u64 > max_bytes {
            return Err(Error::channel(NATS_CHANNEL, "attachment too large"));
        }
        Ok(bytes)
    }

    async fn send(&self, out: Outgoing) -> Result<MessageId> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        // Replies to a shared subject stay there; everything else is a direct conversation and
        // the peer should answer to our inbox.
        let reply_to = if self.config.subscriptions.contains(&out.conversation.0) {
            out.conversation.0.clone()
        } else {
            self.inbox()
        };
        let wire = WireMessage::from_outgoing(&out, &self.name, &id, &reply_to);
        let body = serde_json::to_vec(&wire).map_err(err)?;
        let client = self.client()?;
        client
            .publish(out.conversation.0.clone(), body.into())
            .await
            .map_err(err)?;
        client.flush().await.map_err(err)?;
        Ok(MessageId(id))
    }

    async fn publish_card(&self, card: &serde_json::Value) -> Result<()> {
        if self.config.registry_bucket.is_none() {
            return Ok(());
        }
        let mut card = card.clone();
        if let Some(obj) = card.as_object_mut() {
            obj.insert("user_id".into(), self.name.clone().into());
            obj.insert("inbox".into(), self.inbox().into());
        }
        *self.card.lock().unwrap_or_else(PoisonError::into_inner) = Some(card);
        self.put_card().await?;
        tracing::info!(bucket = ?self.config.registry_bucket, "agent card published");
        Ok(())
    }

    async fn peers(&self) -> Result<Vec<PeerAgent>> {
        let Some(store) = self.registry().await? else {
            return Ok(Vec::new());
        };
        let mut keys = store.keys().await.map_err(err)?;
        let mut peers = Vec::new();
        while let Some(key) = keys.next().await {
            let Ok(key) = key else { continue };
            if key == self.name {
                continue;
            }
            let Ok(Some(value)) = store.get(&key).await else {
                continue;
            };
            let Ok(card) = serde_json::from_slice::<AgentCard>(&value) else {
                continue;
            };
            peers.push(PeerAgent {
                channel: NATS_CHANNEL.into(),
                user_id: key,
                card,
            });
        }
        Ok(peers)
    }

    async fn direct_conversation(&self, user_id: &str) -> Result<ConversationId> {
        Ok(Self::inbox_of(&self.config.subject_prefix, user_id).into())
    }
}
