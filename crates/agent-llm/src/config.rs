use std::fmt;

use serde::Deserialize;

/// LLM settings. Embed this in your agent's config (e.g. `agent.llm`).
///
/// The API key comes from `api_key` (set it via env, e.g. `BASE_AGENT__AGENT__LLM__API_KEY`) or
/// the standard `ANTHROPIC_API_KEY`. `Debug` redacts it.
#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// Model ID. Default: `claude-opus-5-5`.
    pub model: String,
    pub api_key: Option<String>,
    /// API base URL (or `ANTHROPIC_BASE_URL`). Default: `https://api.anthropic.com`.
    pub base_url: Option<String>,
    /// Output cap per response. Streaming requests can afford a high value.
    pub max_tokens: u32,
    /// `output_config.effort`: `low`, `medium`, `high`, `xhigh`, `max`. `claude-opus-5-5`
    /// defaults to `medium`; set explicitly so behavior doesn't change with the model.
    pub effort: Option<String>,
    /// System prompt. `{name}` is replaced with the agent's display name.
    pub system_prompt: String,
    /// Server-side refusal fallbacks (`fallbacks: "default"`). Supported on current Opus,
    /// Sonnet 5.5 and Fable models on the Claude API; turn off for other models/platforms.
    pub fallbacks: bool,
    /// Maximum tool-use round trips per message.
    pub max_tool_rounds: u32,
    /// Minimum time between streaming edits of the reply (chat platforms rate-limit edits).
    pub stream_edit_interval_ms: u64,
    /// Retries for rate limits / overload / 5xx before the response starts.
    pub max_retries: u32,
    /// Fail if the stream is silent this long (the API sends pings while working).
    pub read_timeout_secs: u64,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            model: "claude-opus-5-5".into(),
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
        }
    }
}

impl fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmConfig")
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
