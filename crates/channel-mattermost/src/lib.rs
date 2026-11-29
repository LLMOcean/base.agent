//! Mattermost channel adapter: REST v4 for sending, the WebSocket for events.
//!
//! - Authenticates as a bot (or user) with a personal access token.
//! - Receives `posted` / `post_edited` events over the WebSocket (reconnects with backoff);
//!   only live events are delivered, so nothing is replayed after a restart.
//! - DMs are direct conversations; in channels the agent answers when mentioned, in a thread.
//! - Agent messages carry `io.baseagent.agent` (and payloads) in post `props`.
//! - Supports edits (streamed LLM replies), threads, markdown and typing.
//! - Discovery isn't offered here (no registry); tasks to a known user ID work via DMs.

mod event;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use agent_core::a2a::{AGENT_MARKER, PAYLOAD_FIELD};
use agent_core::{
    Capabilities, ChannelAdapter, ChannelId, ConversationId, Envelope, Error, MessageId, Outgoing,
    Result,
};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

/// Channel ID of the Mattermost adapter.
pub const MATTERMOST_CHANNEL: &str = "mattermost";
/// Mattermost's post length limit.
const MAX_POST_LEN: usize = 16_383;

fn err(e: impl std::fmt::Display) -> Error {
    Error::channel(MATTERMOST_CHANNEL, e)
}

/// `channels.mattermost:` config section. The token comes from env
/// (`BASE_AGENT__CHANNELS__MATTERMOST__TOKEN`).
#[derive(Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MattermostConfig {
    pub enabled: bool,
    /// Server URL, e.g. `https://chat.example.org`.
    pub url: String,
    /// Personal access token of the agent's (bot) account.
    pub token: Option<String>,
    /// In channels, answer in a thread under the message (DMs never use threads).
    pub reply_in_thread: bool,
}

impl Default for MattermostConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: "http://localhost:8065".into(),
            token: None,
            reply_in_thread: true,
        }
    }
}

impl std::fmt::Debug for MattermostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MattermostConfig")
            .field("enabled", &self.enabled)
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("reply_in_thread", &self.reply_in_thread)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Me {
    id: String,
    username: String,
}

pub struct MattermostChannel {
    config: MattermostConfig,
    token: String,
    base: String,
    http: reqwest::Client,
    me: OnceLock<Me>,
    connected: AtomicBool,
    /// channel_id -> channel type ("D" direct, "G" group, "O" open, "P" private).
    channel_types: Mutex<HashMap<String, String>>,
}

impl MattermostChannel {
    pub fn new(config: MattermostConfig) -> Result<Self> {
        let token = config
            .token
            .clone()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                Error::Config("channels.mattermost.token is required (via env)".into())
            })?;
        let base = config.url.trim_end_matches('/').to_owned();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(Error::Config(
                "channels.mattermost.url must be http(s)://…".into(),
            ));
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(err)?;
        Ok(Self {
            config,
            token,
            base,
            http,
            me: OnceLock::new(),
            connected: AtomicBool::new(false),
            channel_types: Mutex::default(),
        })
    }

    fn me(&self) -> Result<&Me> {
        self.me.get().ok_or_else(|| err("not connected"))
    }

    async fn api(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut req = self
            .http
            .request(method, format!("{}/api/v4{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().await.map_err(err)?;
        let status = resp.status();
        let text = resp.text().await.map_err(err)?;
        if !status.is_success() {
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["message"].as_str().map(str::to_owned))
                .unwrap_or(text);
            return Err(err(format!("{path}: {status} {message}")));
        }
        if text.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(err)
    }

    fn cached_type(&self, channel: &str) -> Option<String> {
        self.channel_types
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(channel)
            .cloned()
    }

    fn remember_type(&self, channel: &str, kind: &str) {
        self.channel_types
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(channel.to_owned(), kind.to_owned());
    }

    async fn is_direct(&self, channel: &str) -> bool {
        if let Some(kind) = self.cached_type(channel) {
            return kind == "D";
        }
        match self
            .api(reqwest::Method::GET, &format!("/channels/{channel}"), None)
            .await
        {
            Ok(v) => {
                let kind = v["type"].as_str().unwrap_or("O").to_owned();
                self.remember_type(channel, &kind);
                kind == "D"
            }
            Err(_) => false,
        }
    }

    fn ws_url(&self) -> String {
        let ws = if let Some(rest) = self.base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else {
            format!("ws://{}", self.base.trim_start_matches("http://"))
        };
        format!("{ws}/api/v4/websocket")
    }

    /// One WebSocket session. `Ok(true)`: stop (shutdown or runtime gone); `Ok(false)`: the
    /// connection ended and should be re-established.
    async fn session(
        &self,
        tx: &mpsc::Sender<Envelope>,
        shutdown: &CancellationToken,
    ) -> Result<bool> {
        let mut request = self.ws_url().into_client_request().map_err(err)?;
        let auth = format!("Bearer {}", self.token).parse().map_err(err)?;
        request.headers_mut().insert("Authorization", auth);
        let (mut ws, _) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(err)?;
        let me = self.me()?.clone();
        let mut ping = tokio::time::interval(Duration::from_secs(30));
        ping.tick().await;
        loop {
            let frame = tokio::select! {
                () = shutdown.cancelled() => {
                    let _ = ws.close(None).await;
                    return Ok(true);
                }
                _ = ping.tick() => {
                    ws.send(WsMessage::Ping(Vec::new().into())).await.map_err(err)?;
                    continue;
                }
                frame = ws.next() => frame,
            };
            let text = match frame {
                Some(Ok(WsMessage::Text(t))) => t,
                Some(Ok(WsMessage::Close(_))) | None => return Ok(false),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(err(e)),
            };
            let Ok(event) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if event["event"] == "hello" {
                self.connected.store(true, Ordering::Release);
                tracing::info!(user = %me.username, "mattermost websocket connected");
                continue;
            }
            let Some(parsed) = event::parse(&event, &me.id) else {
                continue;
            };
            if let Some(kind) = &parsed.channel_type {
                self.remember_type(parsed.envelope.conversation.as_str(), kind);
            }
            let direct = match &parsed.channel_type {
                Some(kind) => kind == "D",
                None => self.is_direct(parsed.envelope.conversation.as_str()).await,
            };
            if tx.send(parsed.envelope.direct(direct)).await.is_err() {
                return Ok(true);
            }
        }
    }
}

#[async_trait]
impl ChannelAdapter for MattermostChannel {
    fn id(&self) -> ChannelId {
        MATTERMOST_CHANNEL.into()
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::plain();
        caps.threads = true;
        caps.edits = true;
        caps.reactions = true;
        caps.markdown = true;
        caps.typing = true;
        caps.max_len = Some(MAX_POST_LEN);
        caps
    }

    fn user_id(&self) -> Option<String> {
        self.me.get().map(|m| m.id.clone())
    }

    fn is_ready(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    async fn connect(&self) -> Result<()> {
        let me: Me =
            serde_json::from_value(self.api(reqwest::Method::GET, "/users/me", None).await?)
                .map_err(err)?;
        tracing::info!(user = %me.username, id = %me.id, url = %self.base, "mattermost connected");
        let _ = self.me.set(me);
        Ok(())
    }

    async fn run(&self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) -> Result<()> {
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.session(&tx, &shutdown).await {
                Ok(true) => break,
                Ok(false) => tracing::warn!("mattermost websocket closed; reconnecting"),
                Err(e) => {
                    tracing::warn!(error = %e, retry_in = ?backoff, "mattermost websocket failed")
                }
            }
            self.connected.store(false, Ordering::Release);
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
        self.connected.store(false, Ordering::Release);
        Ok(())
    }

    async fn send(&self, out: Outgoing) -> Result<MessageId> {
        let channel = out.conversation.as_str();
        let root_id = match (&out.thread, &out.reply_to) {
            (Some(thread), _) => Some(thread.0.clone()),
            (None, Some(reply_to))
                if self.config.reply_in_thread && !self.is_direct(channel).await =>
            {
                Some(reply_to.0.clone())
            }
            _ => None,
        };
        let mut props = json!({ AGENT_MARKER: true });
        if let Some(payload) = &out.content.payload {
            props[PAYLOAD_FIELD] = payload.clone();
        }
        let body = json!({
            "channel_id": channel,
            "message": message_text(&out),
            "root_id": root_id.unwrap_or_default(),
            "props": props,
        });
        let post = self
            .api(reqwest::Method::POST, "/posts", Some(body))
            .await?;
        let id = post["id"].as_str().ok_or_else(|| err("post without id"))?;
        Ok(MessageId(id.to_owned()))
    }

    async fn edit(&self, id: &MessageId, out: Outgoing) -> Result<()> {
        self.api(
            reqwest::Method::PUT,
            &format!("/posts/{id}/patch"),
            Some(json!({ "message": message_text(&out) })),
        )
        .await?;
        Ok(())
    }

    async fn fetch_attachment(
        &self,
        attachment: &agent_core::Attachment,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        if attachment.size.is_some_and(|s| s > max_bytes) {
            return Err(err("attachment too large"));
        }
        let id = attachment.source["file_id"]
            .as_str()
            .filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric()))
            .ok_or_else(|| err("not a Mattermost file"))?;
        let mut resp = self
            .http
            .get(format!("{}/api/v4/files/{id}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(err)?;
        if !resp.status().is_success() {
            return Err(err(format!("file download: {}", resp.status())));
        }
        let mut data = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(err)? {
            data.extend_from_slice(&chunk);
            if data.len() as u64 > max_bytes {
                return Err(err("attachment too large"));
            }
        }
        Ok(data)
    }

    async fn typing(&self, conversation: &ConversationId, on: bool) -> Result<()> {
        if !on {
            return Ok(()); // Mattermost clears typing indicators by itself
        }
        let body = json!({ "channel_id": conversation.as_str() });
        if let Err(e) = self
            .api(reqwest::Method::POST, "/users/me/typing", Some(body))
            .await
        {
            tracing::debug!(error = %e, "typing indicator failed");
        }
        Ok(())
    }

    async fn direct_conversation(&self, user_id: &str) -> Result<ConversationId> {
        let me = self.me()?.id.clone();
        let channel = self
            .api(
                reqwest::Method::POST,
                "/channels/direct",
                Some(json!([me, user_id])),
            )
            .await?;
        let id = channel["id"]
            .as_str()
            .ok_or_else(|| err("channel without id"))?;
        self.remember_type(id, "D");
        Ok(id.to_owned().into())
    }
}

/// Markdown if available (Mattermost renders it), else text; within the post length limit.
fn message_text(out: &Outgoing) -> String {
    let text = out.content.markdown.as_ref().unwrap_or(&out.content.text);
    if text.chars().count() <= MAX_POST_LEN {
        return text.clone();
    }
    let mut cut: String = text.chars().take(MAX_POST_LEN - 1).collect();
    cut.push('…');
    cut
}
