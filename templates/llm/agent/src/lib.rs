//! An LLM agent. Most behavior is config: the `agent:` section of `config/agent.yaml` sets the
//! model, instructions, commands, skills, knowledge and MCP tools (see `agent_llm::LlmAgent`).
//! Rust goes in [`Extension`]: typed tools, extra routes, workflow handlers using `agent_llm::Llm`.

use agent_core::prelude::*;
use agent_llm::{LlmAgentBuilder, LlmExtension};
use schemars::JsonSchema;
use serde::Deserialize;

/// The agent: the framework's LLM agent plus this crate's extension.
pub type MyAgent = agent_llm::LlmAgent<Extension>;

/// Extension settings: extra keys in the `agent:` section, next to `llm:`, `instructions:`, ...
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ExtensionConfig {}

pub struct Extension;

#[derive(Deserialize, JsonSchema)]
struct WordCount {
    /// The text to count words in.
    text: String,
}

#[async_trait]
impl LlmExtension for Extension {
    type Config = ExtensionConfig;

    /// Lets `agent check` validate your keys and editors autocomplete them.
    fn config_schema() -> Option<serde_json::Value> {
        Some(agent_llm::schema::of::<ExtensionConfig>())
    }

    async fn init(_config: &ExtensionConfig, agent: &mut LlmAgentBuilder) -> Result<Self> {
        // An example tool; replace it with your own.
        agent.tool(agent_llm::tool(
            "word_count",
            "Count the words in a text.",
            |args: WordCount, _ctx| async move { args.text.split_whitespace().count().to_string() },
        ));
        Ok(Self)
    }
}
