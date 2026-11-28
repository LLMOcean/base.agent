//! Optional LLM support for base-agent.
//!
//! - [`AnthropicClient`]: Claude over the Messages API (streaming, retries, refusal fallbacks,
//!   prompt caching). Default model `claude-opus-5-5`.
//! - [`ToolSet`] / [`Tool`]: client-side tools (in-process, or MCP via `agent-mcp`).
//! - [`run_chat`]: the tool loop.
//! - [`LlmHandler`]: a [`Handler`](agent_core::Handler) that answers chats (streaming the reply
//!   by editing one message) and tasks.
//!
//! Message content flows to the model provider by design; it is never logged or stored here.

mod anthropic;
mod chat;
mod config;
mod handler;
pub mod sse;
mod tools;

pub use anthropic::{AnthropicClient, EventStream};
pub use chat::{ChatOutcome, ChatSink, ChatStop, NullSink, REFUSAL_TEXT, run_chat};
pub use config::LlmConfig;
pub use handler::{LlmHandler, build_messages};
pub use tools::{Tool, ToolOutput, ToolSet, validate};

use async_trait::async_trait;
use serde_json::Value;

/// A model request. `messages` use the Anthropic Messages format; other providers translate.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmRequest {
    pub system: String,
    pub messages: Vec<Value>,
    /// Tool definitions (`ToolSet::definitions`).
    pub tools: Vec<Value>,
}

/// A model provider that streams responses.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn stream(&self, request: &LlmRequest) -> Result<EventStream, LlmError>;
}

/// LLM errors.
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("config: {0}")]
    Config(String),
    /// The API returned an error response.
    #[error("api error {status} ({kind}): {message}")]
    Api {
        status: u16,
        kind: String,
        message: String,
    },
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    /// The stream broke or carried an error event.
    #[error("stream: {0}")]
    Stream(String),
}
