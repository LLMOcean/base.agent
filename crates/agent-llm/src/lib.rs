//! Optional LLM support for base-agent.
//!
//! - Providers behind one trait, [`LlmProvider`], speaking the neutral types in [`model`]:
//!   [`AnthropicClient`] (Claude Messages API: streaming, retries, refusal fallbacks, prompt
//!   caching; default model `claude-opus-5-5`) and [`OpenAiClient`] (OpenAI Chat Completions
//!   and compatible servers: Ollama, vLLM, LM Studio, OpenRouter, ...). Pick one in config with
//!   `llm.provider` and build it with [`LlmConfig::build_provider`].
//! - Tools: [`tool`] turns an async function with typed (`serde` + `schemars`) arguments into a
//!   [`Tool`]; MCP tools come from `agent-mcp`. Tools get a [`ToolContext`] (sender, roles,
//!   peers).
//! - [`run_chat`]: the tool loop. [`LlmHandler`]: a [`Handler`](agent_core::Handler) that answers
//!   chats (streaming the reply by editing one message) and tasks.
//! - [`Llm`]: one-shot calls for workflows in ordinary handlers: `ask`, typed `extract`,
//!   `classify`.
//! - [`LlmAgent`]: a whole agent from config (instructions, commands, skills, [`knowledge`],
//!   MCP tools), extended in Rust with an [`LlmExtension`].
//! - `testing` feature: [`testing::MockProvider`] and HTTP mocks of both APIs.
//!
//! Message content flows to the model provider by design; it is never logged or stored here.

mod agent;
mod anthropic;
mod chat;
pub mod cloud;
mod config;
#[cfg(feature = "eval")]
pub mod eval;
pub mod files;
mod handler;
mod http;
pub mod http_tools;
pub mod knowledge;
mod llm;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod metrics;
pub mod model;
pub mod multi;
mod openai;
pub mod safety;
pub mod schema;
mod sse;
#[cfg(feature = "testing")]
pub mod testing;
mod tools;
pub mod web;

pub use agent::{
    CardConfig, Instructions, LlmAgent, LlmAgentBuilder, LlmAgentConfig, LlmExtension, NoExtension,
    NoExtensionConfig, SkillConfig, project_root,
};
pub use anthropic::AnthropicClient;
pub use chat::{ChatOutcome, ChatSink, ChatStop, NullSink, REFUSAL_TEXT, run_chat};
pub use config::{LlmConfig, OpenAiOptions, ProviderKind};
pub use handler::{LlmHandler, build_messages};
pub use llm::Llm;
pub use model::{
    Message, ModelRequest, Part, ProviderCapabilities, Response, Role, StopReason, StreamEvent,
    ToolSpec, Usage,
};
pub use multi::{PeerToolsConfig, SubagentConfig};
pub use openai::OpenAiClient;
pub use safety::{Limits, ToolPolicy};
pub use tools::{IntoToolOutput, Tool, ToolContext, ToolOutput, ToolSet, tool, validate};

/// Re-exported for `#[derive(JsonSchema)]` on tool arguments and `extract` targets. The derive
/// expects a `schemars` dependency; add `schemars = "1"` or use
/// `#[schemars(crate = "agent_llm::schemars")]`.
pub use schemars;

use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;

/// Stream of [`StreamEvent`]s; ends after `Done`.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>;

/// A model provider that streams responses.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Short provider name for logs and metrics, e.g. `anthropic`, `openai`.
    fn name(&self) -> &str;
    /// The configured default model.
    fn model(&self) -> &str;
    fn capabilities(&self) -> ProviderCapabilities;
    async fn stream(&self, request: &ModelRequest) -> Result<EventStream, LlmError>;

    /// Check credentials and model without spending tokens (`agent doctor`). `Ok(None)`: this
    /// provider can't check; `Ok(Some(info))`: fine.
    async fn check(&self) -> Result<Option<String>, LlmError> {
        Ok(None)
    }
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
    /// The model declined to answer.
    #[error("the model declined the request")]
    Refused,
    /// The answer was unusable (e.g. not JSON matching the schema, or cut off).
    #[error("unusable output: {0}")]
    Output(String),
}
