//! The dev playground: a browser chat with the agent plus a turn inspector, served by the `dev`
//! channel on a loopback address (`channels.dev`, or `agent dev`). For development only: it
//! refuses non-loopback addresses, has no authentication, and keeps nothing — the conversation
//! lives in the browser tab and the inspector shows metadata only.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_core::{
    Capabilities, ChannelAdapter, ChannelId, Content, ConversationId, Envelope, Error, MessageId,
    Outgoing, Result, Sender,
};
use async_trait::async_trait;
use axum::Json;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

pub(crate) const DEV_CHANNEL: &str = "dev";
const PAGE: &str = include_str!("dev_ui.html");

/// `channels.dev` config.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DevConfig {
    pub enabled: bool,
    /// Loopback address for the playground (other addresses are refused).
    pub bind: String,
}

impl Default for DevConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:8099".into(),
        }
    }
}

/// What the browser receives.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum UiEvent {
    Message {
        id: String,
        conversation: String,
        text: String,
        markdown: Option<String>,
    },
    Edit {
        id: String,
        text: String,
        markdown: Option<String>,
    },
    Typing {
        conversation: String,
        on: bool,
    },
}

#[derive(Deserialize)]
struct SendRequest {
    user: String,
    text: String,
}

#[derive(Deserialize)]
struct ReactRequest {
    user: String,
    conversation: String,
    to: String,
    key: String,
}

/// The `dev` channel.
pub(crate) struct DevChannel {
    config: DevConfig,
    events: broadcast::Sender<UiEvent>,
    ready: AtomicBool,
}

#[derive(Clone)]
struct AppState {
    tx: mpsc::Sender<Envelope>,
    events: broadcast::Sender<UiEvent>,
}

impl DevChannel {
    pub(crate) fn new(config: DevConfig) -> Result<Self> {
        let addr: SocketAddr = config
            .bind
            .parse()
            .map_err(|e| Error::channel(DEV_CHANNEL, format!("bind `{}`: {e}", config.bind)))?;
        if !addr.ip().is_loopback() {
            return Err(Error::channel(
                DEV_CHANNEL,
                "the dev playground only listens on loopback addresses (127.0.0.1 / ::1)",
            ));
        }
        let (events, _) = broadcast::channel(256);
        Ok(Self {
            config,
            events,
            ready: AtomicBool::new(false),
        })
    }

    fn sender(user: &str) -> Sender {
        Sender {
            id: user.to_owned(),
            display_name: None,
            is_bot: false,
        }
    }
}

fn conversation_of(user: &str) -> String {
    format!("dev-{user}")
}

async fn page() -> Html<&'static str> {
    Html(PAGE)
}

async fn send(State(s): State<AppState>, Json(r): Json<SendRequest>) -> impl IntoResponse {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let env = Envelope::new(
        id.clone(),
        DEV_CHANNEL,
        conversation_of(&r.user),
        DevChannel::sender(&r.user),
        Content::text(r.text),
    )
    .direct(true);
    let ok = s.tx.send(env).await.is_ok();
    Json(serde_json::json!({ "ok": ok, "id": id }))
}

async fn react(State(s): State<AppState>, Json(r): Json<ReactRequest>) -> impl IntoResponse {
    let env = Envelope::new(
        uuid::Uuid::new_v4().simple().to_string(),
        DEV_CHANNEL,
        r.conversation,
        DevChannel::sender(&r.user),
        Content::text(r.key.clone()),
    )
    .direct(true)
    .with_reaction(r.to, r.key);
    let ok = s.tx.send(env).await.is_ok();
    Json(serde_json::json!({ "ok": ok }))
}

async fn events(
    State(s): State<AppState>,
) -> Sse<impl futures_util::Stream<Item = std::result::Result<Event, std::convert::Infallible>>> {
    let rx = s.events.subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let event = Event::default().json_data(&ev).unwrap_or_default();
                    return Some((Ok(event), rx));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn turns() -> impl IntoResponse {
    Json(agent_telemetry::turns::recent())
}

#[async_trait]
impl ChannelAdapter for DevChannel {
    fn id(&self) -> ChannelId {
        DEV_CHANNEL.into()
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::plain();
        caps.edits = true;
        caps.reactions = true;
        caps.markdown = true;
        caps.typing = true;
        caps
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    async fn run(&self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) -> Result<()> {
        agent_telemetry::turns::enable();
        let state = AppState {
            tx,
            events: self.events.clone(),
        };
        let app = axum::Router::new()
            .route("/", get(page))
            .route("/api/send", post(send))
            .route("/api/react", post(react))
            .route("/api/events", get(events))
            .route("/api/turns", get(turns))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind(&self.config.bind)
            .await
            .map_err(|e| Error::channel(DEV_CHANNEL, format!("bind {}: {e}", self.config.bind)))?;
        self.ready.store(true, Ordering::Release);
        tracing::info!(url = %format!("http://{}/", self.config.bind), "dev playground ready");
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown.cancelled().await })
            .await
            .map_err(|e| Error::channel(DEV_CHANNEL, e))?;
        self.ready.store(false, Ordering::Release);
        Ok(())
    }

    async fn send(&self, out: Outgoing) -> Result<MessageId> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let _ = self.events.send(UiEvent::Message {
            id: id.clone(),
            conversation: out.conversation.to_string(),
            text: out.content.text,
            markdown: out.content.markdown,
        });
        Ok(MessageId(id))
    }

    async fn edit(&self, id: &MessageId, out: Outgoing) -> Result<()> {
        let _ = self.events.send(UiEvent::Edit {
            id: id.to_string(),
            text: out.content.text,
            markdown: out.content.markdown,
        });
        Ok(())
    }

    async fn direct_conversation(&self, user_id: &str) -> Result<ConversationId> {
        Ok(conversation_of(user_id).into())
    }

    async fn typing(&self, conversation: &ConversationId, on: bool) -> Result<()> {
        let _ = self.events.send(UiEvent::Typing {
            conversation: conversation.to_string(),
            on,
        });
        Ok(())
    }
}

/// Shared with `build_channels`.
pub(crate) fn channel(config: &DevConfig) -> anyhow::Result<Arc<dyn ChannelAdapter>> {
    Ok(Arc::new(DevChannel::new(config.clone())?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_non_loopback_addresses() {
        let bad = DevChannel::new(DevConfig {
            enabled: true,
            bind: "0.0.0.0:8099".into(),
        });
        assert!(bad.err().unwrap().to_string().contains("loopback"));
        assert!(DevChannel::new(DevConfig::default()).is_ok());
    }
}
