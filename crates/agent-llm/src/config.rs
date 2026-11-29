use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde::Deserialize;

use crate::cloud::{BedrockOptions, VertexOptions};
use crate::metrics::ModelPrice;
use crate::{AnthropicClient, LlmError, LlmProvider, OpenAiClient};

/// Default Claude model.
pub(crate) const DEFAULT_MODEL: &str = "claude-opus-5-5";

/// Which API to talk to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// Claude Messages API (`ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`).
    #[default]
    Anthropic,
    /// Claude on Amazon Bedrock (see [`crate::cloud`]).
    Bedrock,
    /// Claude on Google Cloud Vertex AI (see [`crate::cloud`]).
    Vertex,
    /// OpenAI Chat Completions or a compatible server (`OPENAI_API_KEY`, `OPENAI_BASE_URL`):
    /// OpenAI, Ollama (`http://localhost:11434/v1`), vLLM, LM Studio, OpenRouter, ...
    Openai,
}

/// LLM settings. Embed this in your agent's config (e.g. `agent.llm`).
///
/// The API key comes from `api_key` (set it via env, e.g. `BASE_AGENT__AGENT__LLM__API_KEY`) or
/// the provider's standard variable. `Debug` redacts it.
#[derive(Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct LlmConfig {
    pub provider: ProviderKind,
    /// Model ID. Default: `claude-opus-5-5` (set it explicitly for `openai`).
    pub model: String,
    pub api_key: Option<String>,
    /// API base URL. Defaults: `https://api.anthropic.com`, `https://api.openai.com/v1`.
    pub base_url: Option<String>,
    /// Output cap per response. Streaming requests can afford a high value.
    pub max_tokens: u32,
    /// Claude `output_config.effort`: `low`, `medium`, `high`, `xhigh`, `max`. `claude-opus-5-5`
    /// defaults to `medium`; set explicitly so behavior doesn't change with the model. Ignored
    /// by `openai` (see `openai.reasoning_effort`).
    pub effort: Option<String>,
    /// System prompt. `{name}` is replaced with the agent's display name.
    pub system_prompt: String,
    /// Claude server-side refusal fallbacks (`fallbacks: "default"`). Supported on current
    /// Opus, Sonnet 5.5 and Fable models on the Claude API (never sent to Bedrock or Vertex);
    /// turn off for other models.
    pub fallbacks: bool,
    /// Maximum tool-use round trips per message.
    pub max_tool_rounds: u32,
    /// Minimum time between streaming edits of the reply (chat platforms rate-limit edits).
    pub stream_edit_interval_ms: u64,
    /// Retries for rate limits / overload / 5xx before the response starts.
    pub max_retries: u32,
    /// Fail if the stream is silent this long.
    pub read_timeout_secs: u64,
    /// Options for `provider: openai`.
    pub openai: OpenAiOptions,
    /// Options for `provider: bedrock`.
    pub bedrock: BedrockOptions,
    /// Options for `provider: vertex`.
    pub vertex: VertexOptions,
    /// Claude: send `eager_input_streaming` on tools (inputs validated locally). Turn off for
    /// older Bedrock deployments that reject the field.
    pub eager_input_streaming: bool,
    /// Prices (USD per million tokens) by model, for the `agent_llm_cost_usd` metric. Empty:
    /// no cost metric.
    pub pricing: BTreeMap<String, ModelPrice>,
}

/// Options for OpenAI-compatible servers.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct OpenAiOptions {
    /// `reasoning_effort` for reasoning models (`low`, `medium`, `high`); unset = not sent
    /// (other models reject it).
    pub reasoning_effort: Option<String>,
    /// Name of the output-limit field: `max_completion_tokens` (OpenAI) or `max_tokens`
    /// (older servers).
    pub max_tokens_field: String,
    /// The server supports `response_format: json_schema` (OpenAI, recent Ollama/vLLM). Off:
    /// structured output is requested in the prompt and validated locally.
    pub structured_output: bool,
}

impl Default for OpenAiOptions {
    fn default() -> Self {
        Self {
            reasoning_effort: None,
            max_tokens_field: "max_completion_tokens".into(),
            structured_output: true,
        }
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Anthropic,
            model: DEFAULT_MODEL.into(),
            api_key: None,
            base_url: None,
            max_tokens: 64_000,
            effort: Some("medium".into()),
            system_prompt: "You are {name}, an assistant in a chat. Answer helpfully and \
                concisely. Use Markdown only when it helps (lists, code)."
                .into(),
            fallbacks: true,
            max_tool_rounds: 10,
            stream_edit_interval_ms: 1_500,
            max_retries: 2,
            read_timeout_secs: 180,
            openai: OpenAiOptions::default(),
            bedrock: BedrockOptions::default(),
            vertex: VertexOptions::default(),
            eager_input_streaming: true,
            pricing: BTreeMap::new(),
        }
    }
}

impl LlmConfig {
    /// Build the configured provider.
    pub fn build_provider(&self) -> Result<Arc<dyn LlmProvider>, LlmError> {
        Ok(match self.provider {
            ProviderKind::Anthropic => Arc::new(AnthropicClient::new(self)?),
            ProviderKind::Bedrock => Arc::new(AnthropicClient::bedrock(self)?),
            ProviderKind::Vertex => Arc::new(AnthropicClient::vertex(self)?),
            ProviderKind::Openai => Arc::new(OpenAiClient::new(self)?),
        })
    }
}

impl fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmConfig")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("base_url", &self.base_url)
            .field("max_tokens", &self.max_tokens)
            .field("effort", &self.effort)
            .field("fallbacks", &self.fallbacks)
            .field("max_tool_rounds", &self.max_tool_rounds)
            .finish_non_exhaustive()
    }
}
